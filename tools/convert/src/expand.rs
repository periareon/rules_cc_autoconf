//! Instrumented expansion of an autoconf project with the bundled autom4te.
//!
//! The pipeline is the one `autoconf/tests/gnu/conformance_tester.py` uses to drive the GNU
//! oracle, minus `./configure`: stage the sources into a scratch directory, run `aclocal` to
//! collect the needed m4 files into `aclocal.m4`, then run `autom4te` with `instrument.m4`
//! loaded ahead of them.  The result is the configure script with marker lines (see
//! `markers.rs`).

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::{NoExpand, Regex};
use thiserror::Error;

use autotools::{Autotools, AutotoolsError, IS_WINDOWS, mkdtemp, posix, rlocation};

/// The autoconf release whose internals `instrument.m4` mirrors.
pub const SUPPORTED_AUTOCONF_VERSION: &str = "2.73";

/// The names a project's autoconf input goes by, in lookup order.
const CONFIGURE_NAMES: [&str; 2] = ["configure.ac", "configure.in"];
/// The header aclocal writes; an aclocal.m4 without it is maintained by hand (readline, bash:
/// every project macro lives there) and must be kept.
const ACLOCAL_GENERATED: &str = "generated automatically by aclocal";
/// The project's own aclocal.m4, staged under its name when it is hand-written.
pub const PROJECT_ACLOCAL: &str = "aclocal.m4";
/// Where aclocal's output goes when the project's aclocal.m4 is hand-written.
const GENERATED_ACLOCAL: &str = "aclocal.gen.m4";
/// What the staged acinclude.m4 starts with: the file checks and m4_fatal disabled.
pub const ACINCLUDE_PRELUDE: &str = concat!(
    "dnl rules_cc_autoconf convert: sources are not staged for the expansion,\n",
    "dnl so the `test -r` file checks of AC_LIBSOURCES / gl_LIBSOURCES are disabled.\n",
    "m4_define([m4_syscmd], [])\n",
    "dnl The expansion is read for its macro calls, never run: a script's\n",
    "dnl m4_fatal (postgres and binutils insist on autoconf 2.69) is reported\n",
    "dnl in the conversion report instead of ending the expansion.\n",
    "m4_define([m4_fatal], [m4_warn([syntax], [m4_fatal ignored by the converter: $1])])\n",
);
/// Files read at expansion time, relative to configure.ac's directory: `m4_include([version])`,
/// `sinclude(config/acx.m4)` and tcl's `builtin(include,../unix/tcl.m4)`.
static INCLUDED_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:(?:m4_s?include|s?include)\(|builtin\(\s*\[?s?include\]?\s*,\s*)\[?([^\]\),]+?)\]?\)")
        .expect("valid regex")
});
/// A command run at expansion time, in configure.ac's directory: BIND's
/// `esyscmd([sed -e 's/^/# /' COPYRIGHT])`.
static SYSCMD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:m4_)?e?syscmd(?:_s)?\(\s*(?:\[([^\]]*)\]|([^()\[\]]*))\s*\)").expect("valid regex")
});
/// What separates the words of such a command.
static COMMAND_WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[^\s"'`;|&<>()=]+"#).expect("valid regex"));
static CONFIG_HEADERS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bA[CM]_CONFIG_HEADERS?\b").expect("valid regex"));
static MACRO_DIRS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"AC_CONFIG_MACRO_DIRS?\(\[?([^\])]*)\]?\)").expect("valid regex"));
/// `aclocal -I DIR` in a bootstrap script: where a project without AC_CONFIG_MACRO_DIRS keeps
/// its macros (tftp-hpa: autoconf/m4).
static ACLOCAL_INCLUDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"aclocal\b[^\n]*?\s-I\s*([^\s"']+)"#).expect("valid regex"));
/// The bootstrap scripts read for `aclocal -I`.
const BOOTSTRAP_SCRIPTS: [&str; 5] = ["autogen.sh", "bootstrap", "bootstrap.sh", "autogen", "buildconf"];
/// The macro directory names tried when nothing names one.
const DEFAULT_MACRO_DIRS: [&str; 5] = ["m4", "autoconf/m4", "config/m4", "acm4", "macros"];
/// The converter's own stand-ins (see pkg_stub.m4); a project's pkg.m4 is not staged.
pub const STUB_DIR: &str = "rccac_m4";
/// Files of a macro directory the stub directory replaces.
const STUBBED_FILES: [&str; 1] = ["pkg.m4"];
/// Never staged from a macro directory: a project whose ACLOCAL_AMFLAGS names `.` or `..` would
/// otherwise bring its own aclocal output (newlib's, with `m4_include([../config/...])` lines
/// autom4te cannot follow from the staging directory) and its cache along.
const UNSTAGED_FILES: [&str; 2] = ["aclocal.m4", "autom4te.cache"];

/// autom4te could not produce an expansion (the Python `ExpandError`), or what it wraps.
#[derive(Debug, Error)]
pub enum ExpandError {
    /// The Python `ExpandError` with its message.
    #[error("{0}")]
    Expand(String),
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
}

/// `ExpandError::Io` for `path`.
fn io_error(path: &Path, source: io::Error) -> ExpandError {
    ExpandError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Where the expansion landed and what the tools said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expansion {
    /// The staging directory.
    pub work_dir: PathBuf,
    /// The expanded, instrumented configure script (`expanded.sh`).
    pub expanded: PathBuf,
    /// The staged configure.ac.
    pub configure_ac: PathBuf,
    /// The aclocal.m4 aclocal wrote, None when it wrote none.
    pub aclocal_m4: Option<PathBuf>,
    /// The relative paths aclocal.m4 includes, in order.
    pub m4_files: Vec<String>,
    /// aclocal's output.
    pub aclocal_log: String,
    /// autom4te's output.
    pub autom4te_log: String,
    /// What the staging and the tools reported, for the conversion report.
    pub warnings: Vec<String>,
    /// autoheader's config.h.in for a configure.ac without AC_CONFIG_HEADERS (mpfr).
    pub autoheader_template: Option<PathBuf>,
}

impl Expansion {
    /// The expanded script's text.
    pub fn read(&self) -> Result<String, ExpandError> {
        read_text(&self.expanded)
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
fn read_text(path: &Path) -> Result<String, ExpandError> {
    let bytes = fs::read(path).map_err(|e| io_error(path, e))?;
    Ok(universal_newlines(&String::from_utf8_lossy(&bytes)))
}

/// `Path.read_text(encoding="utf-8")`: strict UTF-8 with universal newlines.
fn read_text_strict(path: &Path) -> Result<String, ExpandError> {
    let text = fs::read_to_string(path).map_err(|e| io_error(path, e))?;
    Ok(universal_newlines(&text))
}

/// `Path.write_text(text, encoding="utf-8", newline="\n")`.
fn write_text(path: &Path, text: &str) -> Result<(), ExpandError> {
    fs::write(path, text).map_err(|e| io_error(path, e))
}

/// `shutil.copyfile`: the contents only.
fn copyfile(source: &Path, target: &Path) -> Result<(), ExpandError> {
    fs::copy(source, target).map(|_| ()).map_err(|e| io_error(source, e))
}

/// `shutil.copytree(source, target, dirs_exist_ok=True, ignore=...)`: a recursive copy that
/// follows symlinks and skips the names `ignored` accepts, at every level.
fn copytree(source: &Path, target: &Path, ignored: &dyn Fn(&str) -> bool) -> Result<(), ExpandError> {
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
            copyfile(&from, &to)?;
        }
    }
    Ok(())
}

/// A data file of the converter, through the runfiles (the converter only ever runs under
/// Bazel).
pub fn data_file(name: &str) -> Result<PathBuf, ExpandError> {
    let rloc = format!("_main/tools/convert/{name}");
    // NOTE(port): the Python passes `source_repo="_main"` on Windows for the repo mapping;
    // the rlocation paths here are canonical already, so the resolver skips the mapping.
    let _ = IS_WINDOWS;
    match rlocation(&rloc) {
        Some(found) if found.exists() => Ok(found),
        _ => Err(ExpandError::Expand(format!("Cannot locate {rloc}"))),
    }
}

/// Render `instrument.m4` with extra `_rccac_wrap` lines for `extra_wraps`.
pub fn write_instrument(path: &Path, extra_wraps: &[String]) -> Result<PathBuf, ExpandError> {
    let template = read_text_strict(&data_file("instrument.m4")?)?;
    let names: BTreeSet<&String> = extra_wraps.iter().collect();
    let lines: String = names.iter().map(|name| format!("_rccac_wrap([{name}])\n")).collect();
    let text = template.replace("dnl @RCCAC_EXTRA_WRAPS@\n", &lines);
    write_text(path, &text)?;
    Ok(path.to_path_buf())
}

/// The project's configure.ac (or configure.in).
pub fn find_configure(src: &Path) -> Result<PathBuf, ExpandError> {
    for name in CONFIGURE_NAMES {
        let candidate = src.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(ExpandError::Expand(format!(
        "{}: no configure.ac or configure.in. A `configure` script without one is hand-written \
         (ffmpeg, musl, zlib), not autoconf: the converter has no input for it (docs/src/convert.md, \
         \"Which projects\"); the rules still apply by hand, following the migration guide.",
        src.display()
    )))
}

static ACLOCAL_AMFLAGS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^ACLOCAL_AMFLAGS\s*=(.*)$").expect("valid regex"));
static INCLUDE_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-I\s*(\S+)").expect("valid regex"));

/// The macro directories of a project: `AC_CONFIG_MACRO_DIRS`, else the `aclocal -I`
/// directories of its bootstrap script, else the usual names.
pub fn macro_dirs(configure_ac: &Path) -> Result<Vec<String>, ExpandError> {
    let text = read_text(configure_ac)?;
    let root = configure_ac.parent().unwrap_or(Path::new(""));
    let mut dirs: Vec<String> = Vec::new();
    for captures in MACRO_DIRS_RE.captures_iter(&text) {
        dirs.extend(captures[1].split_whitespace().map(str::to_string));
    }
    // `ACLOCAL_AMFLAGS = -I m4 -I src/m4` (libpaper keeps gnulib-comp.m4 in a second
    // directory configure.ac does not name).
    if root.join("Makefile.am").is_file() {
        let makefile = read_text(&root.join("Makefile.am"))?;
        for flags in ACLOCAL_AMFLAGS_RE.captures_iter(&makefile) {
            dirs.extend(INCLUDE_FLAG_RE.captures_iter(&flags[1]).map(|c| c[1].to_string()));
        }
    }
    if dirs.is_empty() {
        for script in BOOTSTRAP_SCRIPTS {
            let candidate = root.join(script);
            if candidate.is_file() {
                let script_text = read_text(&candidate)?;
                dirs.extend(ACLOCAL_INCLUDE_RE.captures_iter(&script_text).map(|c| c[1].to_string()));
            }
        }
    }
    if dirs.is_empty() {
        dirs = DEFAULT_MACRO_DIRS
            .into_iter()
            .filter(|d| has_m4_files(&root.join(d)))
            .map(str::to_string)
            .collect();
    }
    let unique: IndexSet<String> = dirs
        .iter()
        .filter(|d| root.join(d).is_dir())
        .map(|d| d.trim_matches('/').to_string())
        .collect();
    Ok(unique.into_iter().collect())
}

/// `any(directory.glob("*.m4"))`: whether the directory has an entry named `*.m4`.
fn has_m4_files(directory: &Path) -> bool {
    match fs::read_dir(directory) {
        Ok(entries) => entries
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().ends_with(".m4")),
        Err(_) => false,
    }
}

/// Copy the files `text` includes by relative path into the staging directory, and the files
/// those include in turn (texlive's web2c: configure.ac includes `synctexdir/ac/synctex.ac`,
/// which includes a .txt next to it); paths are relative to the project root, as autoconf
/// resolves them.  `renamed` maps paths that climb out of the project to the staged names the
/// text already uses.
fn stage_included_files(
    text: &str,
    src: &Path,
    work: &Path,
    renamed: &IndexMap<String, String>,
    depth: usize,
) -> Result<(), ExpandError> {
    if depth > 3 {
        return Ok(());
    }
    for captures in INCLUDED_FILE_RE.captures_iter(text) {
        let included = captures[1].trim();
        // The text already says the staged name.
        let included_src = renamed
            .iter()
            .find(|(_, staged)| included.starts_with(staged.as_str()))
            .map(|(original, staged)| format!("{original}{}", &included[staged.len()..]))
            .unwrap_or_else(|| included.to_string());
        let source = src.join(&included_src);
        let target = work.join(staged_name(included));
        if included.contains('$') || !source.is_file() {
            continue;
        }
        if !target.exists() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
            }
            copyfile(&source, &target)?;
        }
        stage_included_files(&read_text(&source)?, src, work, renamed, depth + 1)?;
    }
    stage_command_files(text, src, work)?;
    Ok(())
}

/// Copy the files the `esyscmd` commands of `text` name into the staging directory: the
/// commands run there, and one that reads a file next to configure.ac (BIND's
/// `esyscmd([sed ... COPYRIGHT])`) otherwise fails or expands to nothing.  A word of a command
/// is a file when the project has one of that name; a path that climbs out of the project is
/// left alone.
fn stage_command_files(text: &str, src: &Path, work: &Path) -> Result<(), ExpandError> {
    for captures in SYSCMD_RE.captures_iter(text) {
        let command = captures.get(1).or_else(|| captures.get(2)).map_or("", |m| m.as_str());
        for word in COMMAND_WORD_RE.find_iter(command).map(|m| m.as_str()) {
            let source = src.join(word);
            let target = work.join(word);
            if word.contains('$')
                || Path::new(word).is_absolute()
                || staged_name(word) != word
                || !source.is_file()
                || target.exists()
            {
                continue;
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
            }
            copyfile(&source, &target)?;
        }
    }
    Ok(())
}

/// Make `text` say the staged names of the paths it includes that climb out of the project,
/// adding the ones it introduces to `renamed`.
fn rename_climbing_includes(text: &str, renamed: &mut IndexMap<String, String>) -> String {
    for captures in INCLUDED_FILE_RE.captures_iter(text) {
        let included = captures[1].trim();
        if staged_name(included) != included && !renamed.keys().any(|d| included.starts_with(d.as_str())) {
            renamed.insert(included.to_string(), staged_name(included));
        }
    }
    let mut longest_first: Vec<(&String, &String)> = renamed.iter().collect();
    longest_first.sort_by_key(|(original, _)| std::cmp::Reverse(original.len()));
    let mut text = text.to_string();
    for (original, staged) in longest_first {
        text = text.replace(original.as_str(), staged);
    }
    text
}

static NON_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9]+").expect("valid regex"));

/// Where a project-relative path lands in the staging directory: itself, unless it climbs out
/// of the project (texlive's sub-configures say `AC_CONFIG_MACRO_DIRS([../../m4])`), in which
/// case a name inside the staging directory stands in for it.
fn staged_name(relative: &str) -> String {
    let normalised = relative.replace('\\', "/");
    if !normalised.split('/').any(|part| part == "..") {
        return relative.to_string();
    }
    let flattened = NON_ALNUM_RE.replace_all(relative.trim_matches('/'), "_");
    format!("_outside_{}", flattened.trim_matches('_'))
}

/// Copy what aclocal/autom4te need from `src` into `work`.
///
/// Args:
///     src: project root containing configure.ac.
///     work: empty scratch directory.
///     m4_files: explicit m4 files to stage into `work/m4` instead of the project's own
///         macro directories (the gnulib golden tests pass the whole `@gnulib//:all_m4`).
///
/// Returns:
///     The staged configure.ac and the macro directories to pass as `-I`.
pub fn stage(src: &Path, work: &Path, m4_files: Option<&[PathBuf]>) -> Result<(PathBuf, Vec<String>), ExpandError> {
    let configure_ac = find_configure(src)?;
    let configure_name = configure_ac.file_name().expect("find_configure returns a file");
    let staged = work.join(configure_name);
    let text = read_text(&configure_ac)?;
    let (text, version_notes) = pin_version_commands(&text, src)?;
    let dirs = if m4_files.is_none() {
        macro_dirs(&configure_ac)?
    } else {
        Vec::new()
    };
    // Paths that climb out of the project (`AC_CONFIG_MACRO_DIRS([../../m4])`,
    // `m4_include([../../version.ac])` in texlive's sub-configures) are staged under names
    // inside the work directory, and the text says those names.
    let mut renamed: IndexMap<String, String> = dirs
        .iter()
        .filter(|d| staged_name(d) != **d)
        .map(|d| (d.clone(), staged_name(d)))
        .collect();
    let text = rename_climbing_includes(&text, &mut renamed);
    write_text(&staged, &text)?;
    write_text(&work.join("staging_notes.txt"), &version_notes.join("\n"))?;
    // aclocal runs its own autom4te passes without instrument.m4 but always includes
    // acinclude.m4: the file-existence checks (AC_LIBSOURCES, gl_LIBSOURCES: `test -r`
    // through m4_syscmd, AC_FATAL on failure) are disabled there too, since no sources are
    // staged.
    let mut original = String::new();
    if src.join("acinclude.m4").is_file() {
        original = read_text(&src.join("acinclude.m4"))?;
    }
    write_text(&work.join("acinclude.m4"), &format!("{ACINCLUDE_PRELUDE}{original}"))?;
    if src.join("build-aux").is_dir() {
        copytree(&src.join("build-aux"), &work.join("build-aux"), &|_| false)?;
    }
    // Files configure.ac pulls in by relative path (`m4_include([version])`,
    // `m4_include(config/acx.m4)`): aclocal and autom4te read them from the staging
    // directory, so they have to be there.
    stage_included_files(&text, src, work, &renamed, 0)?;
    if hand_written_aclocal(src)?.is_some() {
        // The same for the files a hand-written aclocal.m4 includes (postgres:
        // `m4_include([config/ax_pthread.m4])`; tcl: `../unix/tcl.m4`).
        let aclocal_text = read_text(&src.join(PROJECT_ACLOCAL))?;
        let aclocal_text = rename_climbing_includes(&aclocal_text, &mut renamed);
        write_text(&work.join(PROJECT_ACLOCAL), &aclocal_text)?;
        stage_included_files(&aclocal_text, src, work, &renamed, 0)?;
    }

    if let Some(m4_files) = m4_files {
        let m4_dir = work.join("m4");
        if !m4_dir.is_dir() {
            fs::create_dir(&m4_dir).map_err(|e| io_error(&m4_dir, e))?;
        }
        for m4_file in m4_files {
            let name = m4_file.file_name().unwrap_or_default();
            copyfile(m4_file, &m4_dir.join(name))?;
        }
        // aclocal opens every directory AC_CONFIG_MACRO_DIRS names and fails on a missing one
        // (BIND's `libtool.m4`): they are there, empty, and the macros come from `m4`.
        for captures in MACRO_DIRS_RE.captures_iter(&text) {
            for named in captures[1].split_whitespace() {
                if !named.contains('$') && !Path::new(named).is_absolute() && staged_name(named) == named {
                    let directory = work.join(named);
                    fs::create_dir_all(&directory).map_err(|e| io_error(&directory, e))?;
                }
            }
        }
        return Ok((staged, vec!["m4".to_string()]));
    }

    let mut staged_dirs: Vec<String> = Vec::new();
    for directory in &dirs {
        let source = src.join(directory);
        let staged_dir = staged_name(directory);
        if source.is_dir() {
            copytree(&source, &work.join(&staged_dir), &|name| {
                STUBBED_FILES.contains(&name) || UNSTAGED_FILES.contains(&name)
            })?;
            staged_dirs.push(staged_dir);
        }
    }
    let stub_dir = work.join(STUB_DIR);
    if !stub_dir.is_dir() {
        fs::create_dir(&stub_dir).map_err(|e| io_error(&stub_dir, e))?;
    }
    copyfile(&data_file("pkg_stub.m4")?, &stub_dir.join("pkg.m4"))?;
    let relaxed = relax_exact_autoconf_version(work)?;
    if !relaxed.is_empty() {
        // NOTE(port): the version notes were written without a trailing newline, so the first
        // relaxed note lands on the last version note's line, as in the Python.
        let notes_path = work.join("staging_notes.txt");
        let mut notes = fs::read(&notes_path).map_err(|e| io_error(&notes_path, e))?;
        for line in &relaxed {
            notes.extend_from_slice(format!("{line}\n").as_bytes());
        }
        fs::write(&notes_path, notes).map_err(|e| io_error(&notes_path, e))?;
    }
    staged_dirs.push(STUB_DIR.to_string());
    Ok((staged, staged_dirs))
}

// The GCC toolchain's config/override.m4 (gcc, binutils, gdb, newlib, libgloss): AC_INIT is
// redefined to fail unless the running autoconf is exactly the pinned one.
static GCC_VERSION_CHECK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)AC_DEFUN\(\[_GCC_AUTOCONF_VERSION_CHECK\],\s*\[.*?\n\]\)").expect("valid regex"));
static GCC_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"m4_define\(\[_GCC_AUTOCONF_VERSION\], \[([0-9.]+)\]\)").expect("valid regex"));

/// Disable the GCC family's exact-autoconf-version check in the staged m4 files: the expansion
/// runs the pinned autoconf, not the one the tree was last regenerated with, and the check
/// guards regenerating the tree, which the converter does not do.  Returns a note per file for
/// the report.
fn relax_exact_autoconf_version(work: &Path) -> Result<Vec<String>, ExpandError> {
    let mut notes = Vec::new();
    for path in rglob_m4(work)? {
        let text = read_text(&path)?;
        if !text.contains("_GCC_AUTOCONF_VERSION_CHECK") || !GCC_VERSION_CHECK_RE.is_match(&text) {
            continue;
        }
        write_text(
            &path,
            &GCC_VERSION_CHECK_RE.replace_all(&text, NoExpand("AC_DEFUN([_GCC_AUTOCONF_VERSION_CHECK], [])")),
        )?;
        let wanted = GCC_VERSION_RE.captures(&text).map(|c| c[1].to_string());
        let relative = path.strip_prefix(work).unwrap_or(&path);
        notes.push(format!(
            "{}: requires autoconf {} exactly (the GCC toolchain's override.m4); the check is disabled for the \
             expansion, which runs autoconf {SUPPORTED_AUTOCONF_VERSION}",
            posix(relative),
            wanted.as_deref().unwrap_or("?")
        ));
    }
    Ok(notes)
}

/// Every file named `*.m4` under `work`, symlinked directories not descended, in pathlib's
/// order (component-wise, case-folded on Windows).  A directory of that name (BIND keeps its
/// macros in `libtool.m4/`) is descended like any other.
fn rglob_m4(work: &Path) -> Result<Vec<PathBuf>, ExpandError> {
    fn walk(directory: &Path, found: &mut Vec<PathBuf>) -> Result<(), ExpandError> {
        for entry in fs::read_dir(directory).map_err(|e| io_error(directory, e))? {
            let entry = entry.map_err(|e| io_error(directory, e))?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|e| io_error(&path, e))?;
            if entry.file_name().to_string_lossy().ends_with(".m4") && path.is_file() {
                found.push(path.clone());
            }
            if file_type.is_dir() {
                walk(&path, found)?;
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    walk(work, &mut found)?;
    found.sort_by_cached_key(|path| {
        path.components()
            .map(|c| {
                let part = c.as_os_str().to_string_lossy().into_owned();
                if cfg!(windows) { part.to_lowercase() } else { part }
            })
            .collect::<Vec<String>>()
    });
    Ok(found)
}

/// The project's aclocal.m4 when it is not an aclocal output.
pub fn hand_written_aclocal(src: &Path) -> Result<Option<PathBuf>, ExpandError> {
    let candidate = src.join(PROJECT_ACLOCAL);
    if !candidate.is_file() {
        return Ok(None);
    }
    let head: String = read_text(&candidate)?.chars().take(4096).collect();
    Ok(if head.contains(ACLOCAL_GENERATED) {
        None
    } else {
        Some(candidate)
    })
}

static ESYSCMD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"m4_esyscmd(?:_s)?\(\s*(?:\[([^\]]*)\]|([^()\[\]]*))\s*\)").expect("valid regex"));

/// Replace `m4_esyscmd([build-aux/git-version-gen ...])` with the release version, so the
/// expansion does not depend on git, a shell, or the host.
///
/// The version comes from `.tarball-version` (what git-version-gen itself reads in a release
/// tarball), then `.version`, else "0.0.0".
pub fn pin_version_commands(text: &str, src: &Path) -> Result<(String, Vec<String>), ExpandError> {
    let mut notes: Vec<String> = Vec::new();

    let version = || -> Result<String, ExpandError> {
        // tcpdump: `m4_esyscmd_s(cat VERSION)`.
        for name in [".tarball-version", ".version", "VERSION"] {
            let candidate = src.join(name);
            if candidate.is_file() {
                let value = read_text(&candidate)?.trim().to_string();
                if !value.is_empty() {
                    return Ok(value);
                }
            }
        }
        Ok("0.0.0".to_string())
    };

    let mut failure: Option<ExpandError> = None;
    let replaced = ESYSCMD_RE.replace_all(text, |captures: &regex::Captures| -> String {
        let quoted = captures.get(1);
        let command = quoted.or_else(|| captures.get(2)).map(|m| m.as_str()).unwrap_or("");
        if command.contains("git-version-gen")
            || command.contains("tarball-version")
            || command.to_lowercase().contains("version")
        {
            let value = match version() {
                Ok(value) => value,
                Err(e) => {
                    failure = Some(e);
                    return captures[0].to_string();
                }
            };
            notes.push(format!("configure.ac: `m4_esyscmd([{command}])` replaced by [{value}]"));
            return if quoted.is_some() { format!("[{value}]") } else { value };
        }
        notes.push(format!(
            "configure.ac: `m4_esyscmd([{command}])` left as is (runs at expansion time)"
        ));
        captures[0].to_string()
    });
    let replaced = replaced.into_owned();
    if let Some(e) = failure {
        return Err(e);
    }
    Ok((replaced, notes))
}

static ACLOCAL_INCLUDE_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"m4_include\(\[([^\]]+)\]\)").expect("valid regex"));

/// The relative paths an aclocal.m4 includes, forward-slashed.
fn aclocal_includes(aclocal_m4: &Path) -> Result<Vec<String>, ExpandError> {
    let text = read_text(aclocal_m4)?;
    Ok(ACLOCAL_INCLUDE_LINE_RE
        .captures_iter(&text)
        .map(|c| c[1].replace('\\', "/"))
        .collect())
}

static PUBLIC_MACRO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^A[CU]_DEFUN(?:_ONCE)?\(\[(AC_(?:PROG|TYPE|FUNC|HEADER|STRUCT|SYS|C|CXX|PATH|CHECK|SEARCH|LIB|USE|CANONICAL|OPENMP|EXEEXT|OBJEXT|F77|FC|OBJC|ARG)_[A-Za-z0-9_]*)\]",
    )
    .expect("valid regex")
});
/// Public macros that are never wrapped.
const NEVER_WRAPPED: [&str; 1] = ["AC_CHECK_INCLUDES_DEFAULT"];
static STATIC_WRAP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(A[CM]_[A-Z0-9_]+)\]").expect("valid regex"));
/// Internals that AC_REQUIRE hoists to the top level of configure.ac, where their own checks
/// would otherwise pass for the project's.
const HOISTED_INTERNALS: [&str; 3] = ["_AC_PROG_EGREP_TRADITIONAL", "_AC_PROG_CC_C89", "AC_PROG_EGREP"];

/// Public autoconf macros (AC_PROG_CC, AC_TYPE_OFF_T, ...) worth recording.
///
/// They are not DEFUN-marked (defined before the prelude), so without a CALL range their
/// internals would look like the caller's own checks.
pub fn library_macros(autotools: &Autotools) -> Result<Vec<String>, ExpandError> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    let macro_dir = autotools.autoconf_lib.join("autoconf");
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(&macro_dir).map_err(|e| io_error(&macro_dir, e))? {
        let entry = entry.map_err(|e| io_error(&macro_dir, e))?;
        if entry.file_name().to_string_lossy().ends_with(".m4") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    for path in paths {
        let text = read_text(&path)?;
        names.extend(PUBLIC_MACRO_RE.captures_iter(&text).map(|c| c[1].to_string()));
    }
    names.extend(HOISTED_INTERNALS.iter().map(|s| s.to_string()));
    // The prelude's own list (wrapping twice would nest two CALL ranges).
    let prelude = read_text_strict(&data_file("instrument.m4")?)?;
    let statics: BTreeSet<String> = STATIC_WRAP_RE
        .captures_iter(&prelude)
        .map(|c| c[1].to_string())
        .collect();
    Ok(names
        .into_iter()
        .filter(|name| !NEVER_WRAPPED.contains(&name.as_str()) && !statics.contains(name))
        .collect())
}

/// Stage `src` into `work` and produce `work/expanded.sh`.
pub fn expand(
    autotools: &Autotools,
    src: &Path,
    work: &Path,
    m4_files: Option<&[PathBuf]>,
    extra_wraps: &[String],
    wrap_library: bool,
) -> Result<Expansion, ExpandError> {
    if autotools.autoconf_version != SUPPORTED_AUTOCONF_VERSION {
        return Err(ExpandError::Expand(format!(
            "instrument.m4 mirrors autoconf {SUPPORTED_AUTOCONF_VERSION} internals; the bundled autoconf is {}",
            autotools.autoconf_version
        )));
    }
    fs::create_dir_all(work).map_err(|e| io_error(work, e))?;
    let (configure_ac, dirs) = stage(src, work, m4_files)?;
    let mut wraps: Vec<String> = extra_wraps.to_vec();
    if wrap_library {
        wraps.extend(library_macros(autotools)?);
    }
    let instrument = write_instrument(&work.join("instrument.m4"), &wraps)?;

    let mut warnings: Vec<String> = Vec::new();
    let staging_notes = work.join("staging_notes.txt");
    if staging_notes.is_file() {
        let notes = read_text_strict(&staging_notes)?;
        warnings.extend(
            splitlines(&notes)
                .into_iter()
                .filter(|l| !l.is_empty())
                .map(str::to_string),
        );
    }
    let mut include_args: Vec<String> = Vec::new();
    for directory in &dirs {
        include_args.push("-I".to_string());
        include_args.push(directory.clone());
    }

    // A hand-written aclocal.m4 was staged under its own name; aclocal's collection of the -I
    // macro files then goes to a separate output and both are fed to autom4te, the project's
    // file last.
    let project_aclocal = work.join(PROJECT_ACLOCAL).is_file();
    let (aclocal_m4, m4_list, aclocal_log) =
        run_aclocal(autotools, src, work, &include_args, project_aclocal, &mut warnings)?;
    let (expanded, autom4te_log) = run_autom4te(
        autotools,
        work,
        &configure_ac,
        &instrument,
        &include_args,
        aclocal_m4.as_deref(),
        project_aclocal,
        &mut warnings,
    )?;
    let autoheader_template = autoheader_template(autotools, work, &configure_ac, &include_args, &mut warnings)?;

    Ok(Expansion {
        work_dir: work.to_path_buf(),
        expanded,
        configure_ac,
        aclocal_m4,
        m4_files: m4_list,
        aclocal_log,
        autom4te_log,
        warnings,
        autoheader_template,
    })
}

/// Run aclocal in `work`: the aclocal.m4 it wrote (None when it wrote none), the m4 files that
/// aclocal.m4 includes (the project's hand-written one last), and aclocal's output.
fn run_aclocal(
    autotools: &Autotools,
    src: &Path,
    work: &Path,
    include_args: &[String],
    project_aclocal: bool,
    warnings: &mut Vec<String>,
) -> Result<(Option<PathBuf>, Vec<String>, String), ExpandError> {
    let generated_name = if project_aclocal {
        GENERATED_ACLOCAL
    } else {
        PROJECT_ACLOCAL
    };
    let mut args = include_args.to_vec();
    args.push(format!("--output={generated_name}"));
    let aclocal = autotools.run("aclocal", &args, work, None, false)?;
    let aclocal_log = aclocal.stdout;
    if aclocal.returncode != 0 {
        return Err(ExpandError::Expand(format!(
            "aclocal failed ({}):\n{aclocal_log}",
            aclocal.returncode
        )));
    }
    let generated = work.join(generated_name);
    let aclocal_m4 = if generated.exists() { Some(generated) } else { None };
    let mut m4_list = match &aclocal_m4 {
        Some(path) => aclocal_includes(path)?,
        None => Vec::new(),
    };
    if !src.join("acinclude.m4").is_file() {
        m4_list.retain(|f| f != "acinclude.m4"); // only the staged prelude
    }
    if project_aclocal {
        m4_list.push(PROJECT_ACLOCAL.to_string());
        warnings.push(format!(
            "{PROJECT_ACLOCAL} is maintained by hand (not an aclocal output): \
             its macros are translated like the project's m4 files"
        ));
    }
    Ok((aclocal_m4, m4_list, aclocal_log))
}

/// Run autom4te in `work` with `instrument` loaded ahead of the aclocal files: the expanded
/// configure script and autom4te's output.
#[allow(clippy::too_many_arguments)]
fn run_autom4te(
    autotools: &Autotools,
    work: &Path,
    configure_ac: &Path,
    instrument: &Path,
    include_args: &[String],
    aclocal_m4: Option<&Path>,
    project_aclocal: bool,
    warnings: &mut Vec<String>,
) -> Result<(PathBuf, String), ExpandError> {
    let expanded = work.join("expanded.sh");
    let mut args = vec![
        "--language=Autoconf-without-aclocal-m4".to_string(),
        "--cache=autom4te.cache".to_string(),
        format!("--output={}", file_name(&expanded)),
    ];
    args.extend(include_args.iter().cloned());
    args.push(file_name(instrument));
    if let Some(aclocal_m4) = aclocal_m4 {
        args.push(file_name(aclocal_m4));
    }
    if project_aclocal {
        args.push(PROJECT_ACLOCAL.to_string());
    }
    args.push(file_name(configure_ac));
    let autom4te = autotools.run("autom4te", &args, work, None, false)?;
    let autom4te_log = autom4te.stdout;
    if !expanded.exists() {
        return Err(ExpandError::Expand(format!(
            "autom4te failed ({}):\n{autom4te_log}",
            autom4te.returncode
        )));
    }
    for line in splitlines(&autom4te_log) {
        if line.contains("warning:") || line.contains("error:") {
            warnings.push(line.trim().to_string());
        }
    }
    if autom4te.returncode != 0 {
        // Forbidden-token warnings exit 1 after the output has been written.
        warnings.push(format!("autom4te exited {} (output kept)", autom4te.returncode));
    }
    Ok((expanded, autom4te_log))
}

/// `Path.name` as a string.
fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

static COMMENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)(^|\s)(dnl|#).*$").expect("valid regex"));
static AC_OUTPUT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(\s*AC_OUTPUT\b)").expect("valid regex"));
static MISSING_TEMPLATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"missing template: (\w+)").expect("valid regex"));

/// The config.h template autoheader writes for a configure.ac without AC_CONFIG_HEADERS, None
/// when configure.ac has one (or autoheader wrote none).
///
/// Without AC_CONFIG_HEADERS configure passes every define to the compiler as `-D` flags
/// (DEFS). The rules render defines into a header, so autoheader writes the template such a
/// header needs (what the BCR mpfr overlay keeps by hand as `config.in`).
fn autoheader_template(
    autotools: &Autotools,
    work: &Path,
    configure_ac: &Path,
    include_args: &[String],
    warnings: &mut Vec<String>,
) -> Result<Option<PathBuf>, ExpandError> {
    let configure_text = read_text(configure_ac)?;
    let uncommented = COMMENT_RE.replace_all(&configure_text, ""); // mpfr: `dnl AC_CONFIG_HEADERS(...)`
    if CONFIG_HEADERS_RE.is_match(&uncommented) {
        return Ok(None);
    }
    // autoheader writes the template of AC_CONFIG_HEADERS, so a copy of configure.ac names
    // one (ahead of AC_OUTPUT, where configure.ac has it).
    let template = work.join("autoheader_config.h.in");
    let template_name = file_name(&template);
    let header_line = format!("AC_CONFIG_HEADERS([{}])\n", &template_name[..template_name.len() - 3]);
    let mut copy_text = match AC_OUTPUT_RE.find(&configure_text) {
        Some(found) => format!(
            "{}{header_line}{}{}",
            &configure_text[..found.start()],
            found.as_str(),
            &configure_text[found.end()..]
        ),
        None => format!("{configure_text}\n{header_line}"),
    };
    let copy = work.join("autoheader_configure.ac");
    write_text(&copy, &copy_text)?;
    let mut args = include_args.to_vec();
    args.push(file_name(&copy));
    let mut autoheader = autotools.run("autoheader", &args, work, None, false)?;
    // `AC_DEFINE([X])` without a description has no template: autoheader names each such
    // symbol and writes nothing.  Give them one and retry.
    let missing: Vec<String> = MISSING_TEMPLATE_RE
        .captures_iter(&autoheader.stdout)
        .map(|c| c[1].to_string())
        .collect();
    if !missing.is_empty() && !template.is_file() {
        let templates: String = missing
            .iter()
            .map(|name| format!("AH_TEMPLATE([{name}], [Defined by configure.ac without a description.])\n"))
            .collect();
        copy_text = format!("{templates}{copy_text}");
        write_text(&copy, &copy_text)?;
        autoheader = autotools.run("autoheader", &args, work, None, false)?;
    }
    if template.is_file() {
        return Ok(Some(template));
    }
    let stripped = autoheader.stdout.trim();
    let tail: String = if stripped.is_empty() {
        String::new()
    } else {
        splitlines(stripped)
            .last()
            .copied()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect()
    };
    warnings.push(format!(
        "autoheader exited {}; no config.h template for the defines: {tail}",
        autoheader.returncode
    ));
    Ok(None)
}

/// A fresh, space-free scratch directory for `bazel run` and tests.
///
/// Unique per call: two conversions may run at the same time (autom4te's cache and m4's
/// diversion files would otherwise collide).
pub fn scratch_root(name: &str) -> Result<PathBuf, ExpandError> {
    let base = ["TEST_TMPDIR", "TMPDIR", "TEMP"]
        .into_iter()
        .find_map(|var| env::var(var).ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "/tmp".to_string());
    let base = PathBuf::from(base);
    fs::create_dir_all(&base).map_err(|e| io_error(&base, e))?;
    Ok(mkdtemp(&base, &format!("{name}-"))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write `text` to `path` (the tests' `write_text`).
    fn write(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
    }

    /// `read_text()` of a file the test wrote or the staging produced.
    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn test_macro_dirs_outside_the_project() {
        // texlive's `libs/mpfi/configure.ac` says AC_CONFIG_MACRO_DIRS([../../m4]) and
        // m4_include([../../m4/kpse-common.m4]): both are staged inside the work directory.
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path();
        fs::create_dir(tmp_path.join("m4")).unwrap();
        write(&tmp_path.join("m4/kpse-common.m4"), "AC_DEFUN([KPSE_COMMON], [])\n");
        let project = tmp_path.join("libs/mpfi");
        fs::create_dir_all(&project).unwrap();
        write(
            &project.join("configure.ac"),
            "AC_INIT([mpfi], [1])\nAC_CONFIG_MACRO_DIRS([../../m4])\n\
             m4_include([../../m4/kpse-common.m4])\nm4_include([../../version.ac])\nKPSE_COMMON\nAC_OUTPUT\n",
        );
        write(&tmp_path.join("version.ac"), "m4_define([tex_live_version], [2026])\n");
        let work = tmp_path.join("work");
        fs::create_dir(&work).unwrap();
        let (staged, dirs) = stage(&project, &work, None).unwrap();
        let text = read(&staged);
        assert_eq!(dirs[0], "_outside_m4");
        assert!(work.join("_outside_m4/kpse-common.m4").is_file());
        assert!(text.contains("AC_CONFIG_MACRO_DIRS([_outside_m4])"));
        assert!(text.contains("m4_include([_outside_m4/kpse-common.m4])"));
        assert!(text.contains("m4_include([_outside_version_ac])"));
        assert!(work.join("_outside_version_ac").is_file());
        assert!(!tmp_path.join("m4/work").exists()); // nothing written outside the work dir
    }

    #[test]
    fn test_hand_written_aclocal_includes_are_staged() {
        // postgres: aclocal.m4 is hand-written and m4_includes `config/*.m4`; tcl's includes
        // `../unix/tcl.m4`.  Both land in the work directory and the text says the staged names.
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path();
        let project = tmp_path.join("project");
        fs::create_dir_all(project.join("config")).unwrap();
        write(&project.join("configure.ac"), "AC_INIT([pg], [1])\nPGAC_X\nAC_OUTPUT\n");
        write(
            &project.join("aclocal.m4"),
            "m4_include([config/general.m4])\nm4_include([../shared/tcl.m4])\n",
        );
        write(&project.join("config/general.m4"), "AC_DEFUN([PGAC_X], [])\n");
        fs::create_dir(tmp_path.join("shared")).unwrap();
        write(&tmp_path.join("shared/tcl.m4"), "AC_DEFUN([TCL_X], [])\n");
        let work = tmp_path.join("work");
        fs::create_dir(&work).unwrap();
        stage(&project, &work, None).unwrap();
        assert!(work.join("config/general.m4").is_file());
        assert!(work.join("_outside_shared_tcl_m4").is_file());
        assert!(read(&work.join("aclocal.m4")).contains("m4_include([_outside_shared_tcl_m4])"));
        assert!(read(&work.join("aclocal.m4")).contains("m4_include([config/general.m4])"));
    }

    #[test]
    fn test_plain_macro_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path();
        fs::create_dir(tmp_path.join("m4")).unwrap();
        write(&tmp_path.join("m4/x.m4"), "");
        write(
            &tmp_path.join("configure.ac"),
            "AC_INIT([x], [1])\nAC_CONFIG_MACRO_DIRS([m4])\nm4_include([version])\nm4_include([ac/extra.ac])\n",
        );
        write(&tmp_path.join("version"), "1.0\n");
        fs::create_dir(tmp_path.join("ac")).unwrap();
        write(
            &tmp_path.join("ac/extra.ac"),
            "m4_define([api], m4_include([ac/level.txt]))\n",
        );
        write(&tmp_path.join("ac/level.txt"), "3\n");
        let work = tmp_path.join("work");
        fs::create_dir(&work).unwrap();
        let (_staged, dirs) = stage(tmp_path, &work, None).unwrap();
        assert_eq!(dirs[0], "m4");
        assert!(work.join("version").is_file());
        assert!(work.join("ac/level.txt").is_file()); // included by an included file
    }

    #[test]
    fn test_macro_dir_named_like_an_m4_file() {
        // BIND: AC_CONFIG_MACRO_DIR([libtool.m4]) names a directory, which holds a file of the
        // same name.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("libtool.m4")).unwrap();
        write(
            &src.join("configure.ac"),
            "AC_INIT([x], [1])\nAC_CONFIG_MACRO_DIR([libtool.m4])\nAC_OUTPUT\n",
        );
        write(&src.join("libtool.m4/libtool.m4"), "AC_DEFUN([LT_X], [])\n");
        let work = tmp.path().join("work");
        fs::create_dir(&work).unwrap();
        let (_staged, dirs) = stage(&src, &work, None).unwrap();
        assert_eq!(dirs, ["libtool.m4", STUB_DIR]);
        assert!(work.join("libtool.m4/libtool.m4").is_file());
        assert_eq!(
            rglob_m4(&work).unwrap(),
            [
                work.join("acinclude.m4"),
                work.join("libtool.m4/libtool.m4"),
                work.join(STUB_DIR).join("pkg.m4"),
            ]
        );
    }

    #[test]
    fn test_explicit_m4_files_keep_the_named_macro_dirs() {
        // `--m4-dir` replaces the project's macro directories, but aclocal still opens the ones
        // configure.ac names.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("libtool.m4")).unwrap();
        write(
            &src.join("configure.ac"),
            "AC_INIT([x], [1])\nAC_CONFIG_MACRO_DIR([libtool.m4])\nAC_OUTPUT\n",
        );
        write(&src.join("libtool.m4/libtool.m4"), "AC_DEFUN([LT_X], [])\n");
        let given = tmp.path().join("given.m4");
        write(&given, "AC_DEFUN([GIVEN_X], [])\n");
        let work = tmp.path().join("work");
        fs::create_dir(&work).unwrap();
        let (_staged, dirs) = stage(&src, &work, Some(&[given])).unwrap();
        assert_eq!(dirs, ["m4"]);
        assert!(work.join("m4/given.m4").is_file());
        assert!(work.join("libtool.m4").is_dir());
        assert!(!work.join("libtool.m4/libtool.m4").exists());
    }

    #[test]
    fn test_files_an_esyscmd_reads_are_staged() {
        // BIND builds its copyright header with `esyscmd([sed ... COPYRIGHT])`; the command runs
        // in the staging directory.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("util")).unwrap();
        write(
            &src.join("configure.ac"),
            concat!(
                "esyscmd([sed -e 's/^/# /' -e '/Portions of this code/,$d' COPYRIGHT])dnl\n",
                "AC_INIT([x], m4_esyscmd_s([cat util/release 2>/dev/null]))\n",
                "m4_esyscmd([cat ../outside missing])\nAC_OUTPUT\n",
            ),
        );
        write(&src.join("COPYRIGHT"), "Copyright\n");
        write(&src.join("util/release"), "9.11\n");
        write(&tmp.path().join("outside"), "\n");
        let work = tmp.path().join("work");
        fs::create_dir(&work).unwrap();
        stage(&src, &work, None).unwrap();
        assert_eq!(read(&work.join("COPYRIGHT")), "Copyright\n");
        assert_eq!(read(&work.join("util/release")), "9.11\n");
        assert!(!work.join("missing").exists());
        assert!(!work.join("outside").exists());
    }

    #[test]
    fn test_stage_relaxes_the_gcc_exact_version_check() {
        // newlib and the rest of the GCC toolchain pin one autoconf version in config/override.m4
        // and make AC_INIT fail under any other: the staged copy has the check emptied and the
        // staging notes say so.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("config")).unwrap();
        write(
            &src.join("configure.ac"),
            "AC_INIT([x], [1])\nAC_CONFIG_MACRO_DIRS([config])\nAC_OUTPUT\n",
        );
        write(
            &src.join("config/override.m4"),
            concat!(
                "m4_ifndef([_GCC_AUTOCONF_VERSION],\n  [m4_define([_GCC_AUTOCONF_VERSION], [2.69])])\n",
                "AC_DEFUN([_GCC_AUTOCONF_VERSION_CHECK],\n[m4_if(m4_defn([_GCC_AUTOCONF_VERSION]),\n",
                "  m4_defn([m4_PACKAGE_VERSION]), [],\n",
                "  [m4_fatal([Please use exactly Autoconf ]_GCC_AUTOCONF_VERSION[ instead of ]",
                "m4_defn([m4_PACKAGE_VERSION])[.])])\n])\nm4_define([AC_INIT], m4_defn([AC_INIT])[\n",
                "_GCC_AUTOCONF_VERSION_CHECK\n])\n",
            ),
        );
        let work = tmp.path().join("work");
        fs::create_dir(&work).unwrap();
        stage(&src, &work, None).unwrap();
        let staged = read(&work.join("config/override.m4"));
        assert!(staged.contains("AC_DEFUN([_GCC_AUTOCONF_VERSION_CHECK], [])"));
        assert!(!staged.contains("Please use exactly"));
        let notes = read(&work.join("staging_notes.txt"));
        assert!(notes.contains("config/override.m4: requires autoconf 2.69 exactly"));
    }
}
