//! `bazel run //tools/convert -- <subcommand> ...`
//!
//! Subcommands:
//!   convert  Convert an autoconf project (or selected m4 files of one) into
//!            BUILD files using rules_cc_autoconf.
//!   check    Run GNU configure with the Bazel C++ toolchain and compare its
//!            config headers with the ones Bazel built from the conversion.
//!   expand   Run the instrumented autom4te expansion only and dump the marker
//!            tree (a debugging aid for the converter itself).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::LazyLock;

use clap::{ArgAction, Args, Parser, Subcommand};
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde_json::{Map, Value};

use crate::bcr::{self, Entry};
use crate::bzl;
use crate::check::{self as check_mod, CheckError};
use crate::common::{DEFAULT_COMMAND, TOP_HEADERS};
use crate::decisions::{DecisionError, Decisions, MIGRATION_GUIDE};
use crate::emit;
use crate::expand::{self as expand_mod, ExpandError, Expansion};
use crate::index::{PortIndex, ports_checkout};
use crate::ir::Package;
use crate::libraries as libraries_mod;
use crate::markers::{self, Item, Node, Text, Tree};
use crate::modulebazel as modulebazel_mod;
use crate::ownership;
use crate::ports::PortSnapshot;
use crate::project::{self as project_mod, ProjectError, ProjectOptions, ProjectResult, SubdirGate};
use crate::source as source_mod;
use crate::translate::{Options, ProjectState, Translator};
use crate::vendor;
use autotools::{Autotools, AutotoolsError, posix, rlocation};

/// The command line's description, `argparse`'s `description=__doc__`.
const DESCRIPTION: &str = "`bazel run //tools/convert -- <subcommand> ...`

Subcommands:
  convert  Convert an autoconf project (or selected m4 files of one) into
           BUILD files using rules_cc_autoconf.
  check    Run GNU configure with the Bazel C++ toolchain and compare its
           config headers with the ones Bazel built from the conversion.
  expand   Run the instrumented autom4te expansion only and dump the marker
           tree (a debugging aid for the converter itself).";

// -- errors -------------------------------------------------------------------

/// How a command ends other than by returning an exit code: the Python's `SystemExit(msg)`
/// (the message on stderr, exit 1), a `DecisionError` (`error: ...`, exit 2, caught in
/// `main`), or an exception nothing catches (a traceback in Python; the message, exit 1).
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// `raise SystemExit(msg)`: the message is printed as is and the exit code is 1.
    #[error("{0}")]
    Exit(String),
    /// A decisions file the converter rejects: `error: {0}`, exit code 2.
    #[error("{0}")]
    Decision(#[from] DecisionError),
    /// An error the Python would not catch (an `OSError`, a `RuntimeError`, ...).
    #[error("{0}")]
    Other(String),
}

impl CliError {
    /// An uncaught error, from anything that displays.
    fn other(error: impl std::fmt::Display) -> Self {
        CliError::Other(error.to_string())
    }

    /// `CliError::Other` for an I/O failure on `path`.
    fn io(path: &Path, error: io::Error) -> Self {
        CliError::Other(format!("{}: {error}", path.display()))
    }
}

impl From<bcr::Error> for CliError {
    /// The `ValueError`s of `bcr.entry` / `bcr.vendored_entry` are what `_apply_entry` turns
    /// into a `SystemExit`; a conflict placing the entry is one too (`_convert_project`).
    fn from(error: bcr::Error) -> Self {
        match error {
            bcr::Error::NotRegistryEntry { .. } | bcr::Error::RegistryEntry { .. } => CliError::Exit(error.to_string()),
            bcr::Error::Ownership(ownership::Error::Conflict(conflict)) => CliError::Exit(conflict.to_string()),
            other => CliError::other(other),
        }
    }
}

impl From<ownership::Error> for CliError {
    /// `except ownership.Conflict as error: raise SystemExit(str(error))`.
    fn from(error: ownership::Error) -> Self {
        match error {
            ownership::Error::Conflict(conflict) => CliError::Exit(conflict.to_string()),
            other => CliError::other(other),
        }
    }
}

impl From<ProjectError> for CliError {
    fn from(error: ProjectError) -> Self {
        match error {
            ProjectError::Decision(error) => CliError::Decision(error),
            other => CliError::other(other),
        }
    }
}

impl From<source_mod::Error> for CliError {
    fn from(error: source_mod::Error) -> Self {
        CliError::other(error)
    }
}

impl From<AutotoolsError> for CliError {
    fn from(error: AutotoolsError) -> Self {
        CliError::other(error)
    }
}

impl From<bzl::Error> for CliError {
    fn from(error: bzl::Error) -> Self {
        CliError::other(error)
    }
}

impl From<crate::index::Error> for CliError {
    fn from(error: crate::index::Error) -> Self {
        CliError::other(error)
    }
}

impl From<crate::ports::Error> for CliError {
    fn from(error: crate::ports::Error) -> Self {
        CliError::other(error)
    }
}

impl From<crate::starlark::LiteralError> for CliError {
    fn from(error: crate::starlark::LiteralError) -> Self {
        CliError::other(error)
    }
}

/// `Result` of the commands and their helpers.
type CliResult<T> = Result<T, CliError>;

// -- the command line -----------------------------------------------------------

/// The command line: the `convert`, `check` and `expand` subcommands (`build_parser`).
#[derive(Debug, Parser)]
#[command(name = "convert", about = DESCRIPTION, long_about = DESCRIPTION, disable_version_flag = true)]
pub struct Cli {
    /// `--profile FILE`: the Python wrote a cProfile of the run; the port accepts the flag and
    /// says it does nothing with it.
    #[arg(
        long,
        value_name = "FILE",
        help = "write a cProfile of the run to FILE (pstats format) and a summary to FILE.txt"
    )]
    pub profile: Option<String>,
    /// The subcommand.
    #[command(subcommand)]
    pub command: Command,
}

/// The three subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// `convert`.
    #[command(about = "convert a project to BUILD files")]
    Convert(Box<ConvertArgs>),
    /// `check`.
    #[command(about = "run GNU configure with the Bazel C++ toolchain and compare config headers")]
    Check(CheckArgs),
    /// `expand`.
    #[command(about = "instrumented autom4te expansion")]
    Expand(ExpandArgs),
}

/// The `convert` subcommand's flags (`argparse.Namespace`), plus the attributes the commands
/// set on the namespace while they run (`entry`, `reproduce`, `mirror_urls`, `wrap_library`,
/// `_source_path`).
#[derive(Debug, Args)]
pub struct ConvertArgs {
    /// `--src`.
    #[arg(
        long,
        help = "the sources: a directory with configure.ac, a release archive, or its URL"
    )]
    pub src: Option<String>,
    /// `--subdir DIR`.
    #[arg(
        long,
        value_name = "DIR",
        help = "the directory of configure.ac inside --src when it is not the root (tcl: unix)"
    )]
    pub subdir: Option<String>,
    /// `--m4-dir DIR`, repeatable.
    #[arg(
        long = "m4-dir",
        value_name = "DIR",
        action = ArgAction::Append,
        help = "stage the *.m4 files of DIR instead of the project's own macro dirs"
    )]
    pub m4_dir: Vec<String>,
    /// `--wrap MACRO`, repeatable; `cmd_convert` adds every ported macro.
    #[arg(long, value_name = "MACRO", action = ArgAction::Append, help = "also record calls of this macro")]
    pub wrap: Vec<String>,
    /// `--keep-work`.
    #[arg(long = "keep-work", help = "keep the scratch directory")]
    pub keep_work: bool,
    /// `--out`.
    #[arg(
        long,
        help = "output directory (with --bcr-entry or --http-archive-entry: a scratch directory for the report, by \
                default a temporary one)"
    )]
    pub out: Option<String>,
    /// `--bcr-entry DIR`.
    #[arg(
        long = "bcr-entry",
        value_name = "DIR",
        help = "a registry checkout's modules/<name>/<version>: write the entry there, taking the archive from its \
                source.json (or --src and --integrity the first time) and the decisions from its decisions.bzl; the \
                hand-written BUILD.bazel files in its overlay are kept and read"
    )]
    pub bcr_entry: Option<String>,
    /// `--http-archive-entry DIR`.
    #[arg(
        long = "http-archive-entry",
        value_name = "DIR",
        help = "a consumer's 3rdparty/<name>: write the generated BUILD file there as BUILD.<name>.bazel for \
                http_archive(build_file = ...), with decisions.bzl and source.json read from it as for --bcr-entry; \
                only for a conversion that is one BUILD file"
    )]
    pub http_archive_entry: Option<String>,
    /// `--only FILE`, repeatable.
    #[arg(
        long,
        value_name = "FILE",
        action = ArgAction::Append,
        help = "translate only the AC_DEFUNs of this m4 file (basename); repeatable"
    )]
    pub only: Vec<String>,
    /// `--layout {per-file,package}`.
    #[arg(
        long,
        value_parser = ["per-file", "package"],
        help = "one package per m4 file, or a single package (default: per-file with --only, package otherwise)"
    )]
    pub layout: Option<String>,
    /// `--package-prefix`.
    #[arg(
        long = "package-prefix",
        default_value = "m4/",
        help = "per-file layout: packages land at <prefix><stem> (default m4/)"
    )]
    pub package_prefix: String,
    /// `--in-repo`: `in_repo = True`; see `in_repo()`.
    #[arg(
        long = "in-repo",
        overrides_with = "external",
        help = "emit for this repository (autoconf_cache, // labels)"
    )]
    pub in_repo: bool,
    /// `--external`: `in_repo = False`; see `in_repo()`.
    #[arg(
        long,
        overrides_with = "in_repo",
        help = "emit for an external project (@rules_cc_autoconf labels)"
    )]
    pub external: bool,
    /// `--vendor-ports`.
    #[arg(
        long = "vendor-ports",
        help = "copy the gnulib ports the project uses into third_party/rules_cc_autoconf/ of the project (no \
                dependency on rules_cc_autoconf's ports; run from its checkout, or pass --index <checkout>)"
    )]
    pub vendor_ports: bool,
    /// `--inline-checks`.
    #[arg(
        long = "inline-checks",
        help = "declare the gnulib ports the project uses as targets of its own packages, in place of the \
                dependencies on @rules_cc_autoconf//gnulib/..., so their checks compile under the project's flags \
                (its pinned language standard); //autoconf/... ports stay dependencies"
    )]
    pub inline_checks: bool,
    /// `--allow-upstream MODULE`, repeatable.
    #[arg(
        long = "allow-upstream",
        value_name = "MODULE",
        action = ArgAction::Append,
        help = "let this registry dependency move to a newer upstream release (by default an entry's dependencies \
                take the newest `.bcr.N` of the release they already depend on)"
    )]
    pub allow_upstream: Vec<String>,
    /// `--index`.
    #[arg(
        long,
        default_value = "auto",
        help = "where the hand ports are: a workspace path, `snapshot`, `auto`, `none`"
    )]
    pub index: String,
    /// `--gnulib-commit`.
    #[arg(
        long = "gnulib-commit",
        help = "gnulib commit for docstring URLs of unported m4 files"
    )]
    pub gnulib_commit: Option<String>,
    /// `--annotate`.
    #[arg(
        long,
        help = "comment every generated check, dep and rule with the m4 it came from (off by default: the BUILD \
                file stays short)"
    )]
    pub annotate: bool,
    /// `--buildifier`.
    #[arg(
        long,
        default_value = "auto",
        help = "buildifier to format the output with (`auto`, `none`, or a path)"
    )]
    pub buildifier: String,
    /// `--bundled-decisions FILE`.
    #[arg(
        long = "bundled-decisions",
        default_value = "auto",
        value_name = "FILE",
        help = "the decisions bundled with the ports, read beneath the project's own (default: the checkout's \
                gnulib/m4/decisions.bzl; `none` to read none)"
    )]
    pub bundled_decisions: String,
    /// `--decisions FILE`.
    #[arg(
        long,
        value_name = "FILE",
        help = "Starlark decisions file for constructs without a mechanical translation (default: decisions.bzl in \
                --out; created and extended by the converter)"
    )]
    pub decisions: Option<String>,
    /// `--dev`.
    #[arg(
        long,
        help = "project mode: MODULE.bazel gets a local_path_override to this checkout"
    )]
    pub dev: bool,
    /// `--bcr`.
    #[arg(
        long,
        help = "project mode: also write a Bazel Central Registry entry under <out>/modules/"
    )]
    pub bcr: bool,
    /// `--bcr-version`.
    #[arg(long = "bcr-version", help = "registry version (default: the package version)")]
    pub bcr_version: Option<String>,
    /// `--source-url`.
    #[arg(
        long = "source-url",
        help = "release archive URL for source.json (required with --bcr)"
    )]
    pub source_url: Option<String>,
    /// `--integrity`.
    #[arg(long, help = "release archive integrity, sha256-... (required with --bcr)")]
    pub integrity: Option<String>,
    /// `--strip-prefix`.
    #[arg(long = "strip-prefix", help = "release archive strip_prefix")]
    pub strip_prefix: Option<String>,
    /// `--homepage`.
    #[arg(long, help = "project homepage for metadata.json (default: AC_INIT's URL argument)")]
    pub homepage: Option<String>,
    /// `args.entry`: the registry or vendored entry `_apply_entry` found, None without one.
    #[arg(skip)]
    pub entry: Option<Entry>,
    /// `args.reproduce`: the reproduce command as taken at the start of the run.
    #[arg(skip)]
    pub reproduce: Option<String>,
    /// `args.mirror_urls`: the entry's mirrors, tried when the URL is unreachable.
    #[arg(skip)]
    pub mirror_urls: Vec<String>,
    /// `args.wrap_library`: whether the expansion wraps every library macro (project mode).
    #[arg(skip)]
    pub wrap_library: bool,
    /// `args._source_path`: the resolved source directory, once resolved.
    #[arg(skip)]
    pub source_path: Option<PathBuf>,
}

impl ConvertArgs {
    /// `args.in_repo`: True after `--in-repo`, False after `--external`, None when neither
    /// was given (the last of the two wins, as with argparse's shared `dest`).
    pub fn in_repo(&self) -> Option<bool> {
        if self.in_repo {
            Some(true)
        } else if self.external {
            Some(false)
        } else {
            None
        }
    }
}

/// The `check` subcommand's flags.
#[derive(Debug, Args)]
pub struct CheckArgs {
    /// `--src`.
    #[arg(
        long,
        required = true,
        help = "the sources: a directory with configure.ac, a release archive, or its URL"
    )]
    pub src: String,
    /// `--out`.
    #[arg(long, required = true, help = "where the GNU results and diffs go")]
    pub out: String,
    /// `--bazel-config-h [NAME=]FILE`, repeatable.
    #[arg(
        long = "bazel-config-h",
        value_name = "[NAME=]FILE",
        action = ArgAction::Append,
        help = "a config header Bazel built from the converted BUILD; NAME is the AC_CONFIG_HEADERS output it \
                corresponds to (default: the file name)"
    )]
    pub bazel_config_h: Vec<String>,
    /// `--configure-arg ARG`, repeatable.
    #[arg(
        long = "configure-arg",
        value_name = "ARG",
        action = ArgAction::Append,
        help = "arguments for ./configure (default: the conformance tests' cache presets)"
    )]
    pub configure_arg: Vec<String>,
    /// `--regenerate`.
    #[arg(long, help = "run aclocal and autoconf even if the tree ships a configure script")]
    pub regenerate: bool,
    /// `--cc-env`, hidden (`argparse.SUPPRESS`).
    #[arg(long = "cc-env", hide = true)]
    pub cc_env: Option<String>,
    /// `args._source_path`: the resolved source directory, once resolved.
    #[arg(skip)]
    pub source_path: Option<PathBuf>,
}

/// The `expand` subcommand's flags.
#[derive(Debug, Args)]
pub struct ExpandArgs {
    /// `--src`.
    #[arg(
        long,
        required = true,
        help = "the sources: a directory with configure.ac, a release archive, or its URL"
    )]
    pub src: String,
    /// `--subdir DIR`.
    #[arg(
        long,
        value_name = "DIR",
        help = "the directory of configure.ac inside --src when it is not the root (tcl: unix)"
    )]
    pub subdir: Option<String>,
    /// `--m4-dir DIR`, repeatable.
    #[arg(
        long = "m4-dir",
        value_name = "DIR",
        action = ArgAction::Append,
        help = "stage the *.m4 files of DIR instead of the project's own macro dirs"
    )]
    pub m4_dir: Vec<String>,
    /// `--wrap MACRO`, repeatable.
    #[arg(long, value_name = "MACRO", action = ArgAction::Append, help = "also record calls of this macro")]
    pub wrap: Vec<String>,
    /// `--keep-work`.
    #[arg(long = "keep-work", help = "keep the scratch directory")]
    pub keep_work: bool,
    /// `--out`.
    #[arg(long, required = true, help = "where to write expanded.sh and tree.json")]
    pub out: String,
    /// `args._source_path`: the resolved source directory, once resolved.
    #[arg(skip)]
    pub source_path: Option<PathBuf>,
}

/// What `_source`, `_run_expansion` and `_cleanup` read from a subcommand's namespace
/// (`getattr(args, ..., default)` for the attributes a subcommand lacks).
pub trait InputArgs {
    /// `args.src`.
    fn src(&self) -> &str;
    /// `args.subdir`.
    fn subdir(&self) -> Option<&str> {
        None
    }
    /// `args.integrity`.
    fn integrity(&self) -> Option<&str> {
        None
    }
    /// `args.mirror_urls`.
    fn mirror_urls(&self) -> &[String] {
        &[]
    }
    /// `args.m4_dir`.
    fn m4_dir(&self) -> &[String] {
        &[]
    }
    /// `args.wrap`.
    fn wrap(&self) -> &[String] {
        &[]
    }
    /// `args.keep_work`.
    fn keep_work(&self) -> bool {
        false
    }
    /// `args.wrap_library`.
    fn wrap_library(&self) -> bool {
        false
    }
    /// `args._source_path`, the cache of `_source`.
    fn source_cache(&mut self) -> &mut Option<PathBuf>;
}

impl InputArgs for ConvertArgs {
    fn src(&self) -> &str {
        self.src.as_deref().unwrap_or_default()
    }

    fn subdir(&self) -> Option<&str> {
        self.subdir.as_deref()
    }

    fn integrity(&self) -> Option<&str> {
        self.integrity.as_deref()
    }

    fn mirror_urls(&self) -> &[String] {
        &self.mirror_urls
    }

    fn m4_dir(&self) -> &[String] {
        &self.m4_dir
    }

    fn wrap(&self) -> &[String] {
        &self.wrap
    }

    fn keep_work(&self) -> bool {
        self.keep_work
    }

    fn wrap_library(&self) -> bool {
        self.wrap_library
    }

    fn source_cache(&mut self) -> &mut Option<PathBuf> {
        &mut self.source_path
    }
}

impl InputArgs for CheckArgs {
    fn src(&self) -> &str {
        &self.src
    }

    fn source_cache(&mut self) -> &mut Option<PathBuf> {
        &mut self.source_path
    }
}

impl InputArgs for ExpandArgs {
    fn src(&self) -> &str {
        &self.src
    }

    fn subdir(&self) -> Option<&str> {
        self.subdir.as_deref()
    }

    fn m4_dir(&self) -> &[String] {
        &self.m4_dir
    }

    fn wrap(&self) -> &[String] {
        &self.wrap
    }

    fn keep_work(&self) -> bool {
        self.keep_work
    }

    fn source_cache(&mut self) -> &mut Option<PathBuf> {
        &mut self.source_path
    }
}

// -- paths and files ------------------------------------------------------------

/// `--decisions`, or `decisions.bzl` in the output directory.
fn decisions_path(args: &ConvertArgs, out: &Path) -> PathBuf {
    match &args.decisions {
        Some(decisions) => resolve(decisions),
        None => out.join("decisions.bzl"),
    }
}

#[cfg(test)]
thread_local! {
    /// The tests' `monkeypatch.setenv("BUILD_WORKING_DIRECTORY", ...)`, without touching the
    /// process environment (which other threads read).
    static INVOCATION_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// The directory `bazel run` was invoked from (`BUILD_WORKING_DIRECTORY`), else the current one.
fn invocation_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = INVOCATION_DIR.with(|dir| dir.borrow().clone()) {
        return dir;
    }
    std::env::var_os("BUILD_WORKING_DIRECTORY")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// The absolute, normalized form of `path` (the converter never canonicalizes, see `paths`).
fn resolve_path(path: &Path) -> PathBuf {
    autotools::paths::absolute(path)
}

/// Paths on the command line are relative to where `bazel run` was invoked.
fn resolve(path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        resolve_path(&invocation_dir().join(candidate))
    }
}

/// `path.relative_to(base)` when `path` is under `base` (`is_relative_to`).
fn relative_to<'a>(path: &'a Path, base: &Path) -> Option<&'a Path> {
    path.strip_prefix(base).ok()
}

/// `PurePath.as_posix()`.
fn as_posix(path: &Path) -> String {
    posix(path)
}

/// `Path.name`.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `sorted()` of paths: Python compares the lists of parts.
fn sort_paths(paths: &mut [PathBuf]) {
    paths.sort_by_cached_key(|path| {
        path.components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<String>>()
    });
}

/// Python's text-mode newline translation (`\r\n` and `\r` become `\n`).
fn universal_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// `Path.read_text(encoding="utf-8")`.
fn read_text(path: &Path) -> CliResult<String> {
    let text = std::fs::read_to_string(path).map_err(|error| CliError::io(path, error))?;
    Ok(universal_newlines(&text))
}

/// `Path.read_text(encoding="utf-8", errors="replace")`.
fn read_text_replace(path: &Path) -> CliResult<String> {
    let bytes = std::fs::read(path).map_err(|error| CliError::io(path, error))?;
    Ok(universal_newlines(&String::from_utf8_lossy(&bytes)))
}

/// `Path.write_text(text, encoding="utf-8", newline="\n")`.
fn write_text(path: &Path, text: &str) -> CliResult<()> {
    std::fs::write(path, text).map_err(|error| CliError::io(path, error))
}

/// `Path.mkdir(parents=True, exist_ok=True)`.
fn mkdir_p(path: &Path) -> CliResult<()> {
    std::fs::create_dir_all(path).map_err(|error| CliError::io(path, error))
}

/// `shutil.rmtree(path, ignore_errors=True)`.
fn rmtree(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}

/// `Path.rglob("*")`: every entry below `root` (not `root` itself), directories not followed
/// through symlinks, in no particular order; callers sort.
fn walk(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        out.push(path.clone());
        if is_dir {
            walk(&path, out);
        }
    }
}

/// `Path.rglob(name)`: the entries below `root` called `name`.
fn rglob(root: &Path, name: &str) -> Vec<PathBuf> {
    let mut all = Vec::new();
    walk(root, &mut all);
    all.into_iter()
        .filter(|path| path.file_name().is_some_and(|found| found == name))
        .collect()
}

/// The source directory of `--src`: a directory, a release archive or its URL (fetched once).
fn source(args: &mut impl InputArgs) -> CliResult<PathBuf> {
    if let Some(cached) = args.source_cache() {
        return Ok(cached.clone());
    }
    let mut cached = source_mod::resolve(args.src(), &invocation_dir(), args.integrity(), args.mirror_urls())?;
    if let Some(subdir) = args.subdir().filter(|subdir| !subdir.is_empty()) {
        cached = cached.join(subdir);
    }
    *args.source_cache() = Some(cached.clone());
    Ok(cached)
}

/// The whole source tree: `_source(args)` without the `--subdir`.
fn source_root(args: &mut impl InputArgs) -> CliResult<PathBuf> {
    let src = source(args)?;
    let Some(subdir) = args.subdir().filter(|subdir| !subdir.is_empty()) else {
        return Ok(src);
    };
    let mut root = src;
    for _ in 0..Path::new(subdir).components().count() {
        root.pop();
    }
    Ok(root)
}

// -- the reproduce command ------------------------------------------------------------

/// Flags of the convert subcommand that do not shape the output: left out of the reproduce
/// command.
const UNREPRODUCED: [&str; 3] = ["keep_work", "buildifier", "help"];
/// What an entry directory supplies (its source.json, decisions.bzl, the hand-written BUILD
/// files).
const ENTRY_SUPPLIED: [&str; 9] = [
    "src",
    "out",
    "decisions",
    "source_url",
    "integrity",
    "strip_prefix",
    "homepage",
    "bcr",
    "bcr_version",
];
/// The flags whose values are paths, spelled relative by `spell`.
const PATH_FLAGS: [&str; 8] = [
    "src",
    "out",
    "decisions",
    "m4_dir",
    "only",
    "bcr_entry",
    "http_archive_entry",
    "index",
];

/// One `convert` flag as argparse holds it: its action's kind, with the value it has now and
/// the default it is compared with.
enum FlagValue<'a> {
    /// `store_true` / `store_false`: `(value, const)`; the flag is written when the value is
    /// set and equals the constant.
    Bool(Option<bool>, bool),
    /// `append`: every item.
    Append(&'a [String]),
    /// `store`: `(value, default)`; written when the value is neither None nor the default.
    Store(Option<&'a str>, Option<&'a str>),
}

/// The `convert` parser's actions in the help's order: `(dest, option string, value)`.
fn convert_actions(args: &ConvertArgs) -> Vec<(&'static str, &'static str, FlagValue<'_>)> {
    let in_repo = args.in_repo();
    vec![
        ("src", "--src", FlagValue::Store(args.src.as_deref(), None)),
        ("subdir", "--subdir", FlagValue::Store(args.subdir.as_deref(), None)),
        ("m4_dir", "--m4-dir", FlagValue::Append(&args.m4_dir)),
        ("wrap", "--wrap", FlagValue::Append(&args.wrap)),
        ("keep_work", "--keep-work", FlagValue::Bool(Some(args.keep_work), true)),
        ("out", "--out", FlagValue::Store(args.out.as_deref(), None)),
        (
            "bcr_entry",
            "--bcr-entry",
            FlagValue::Store(args.bcr_entry.as_deref(), None),
        ),
        (
            "http_archive_entry",
            "--http-archive-entry",
            FlagValue::Store(args.http_archive_entry.as_deref(), None),
        ),
        ("only", "--only", FlagValue::Append(&args.only)),
        ("layout", "--layout", FlagValue::Store(args.layout.as_deref(), None)),
        (
            "package_prefix",
            "--package-prefix",
            FlagValue::Store(Some(&args.package_prefix), Some("m4/")),
        ),
        ("in_repo", "--in-repo", FlagValue::Bool(in_repo, true)),
        ("in_repo", "--external", FlagValue::Bool(in_repo, false)),
        (
            "vendor_ports",
            "--vendor-ports",
            FlagValue::Bool(Some(args.vendor_ports), true),
        ),
        (
            "inline_checks",
            "--inline-checks",
            FlagValue::Bool(Some(args.inline_checks), true),
        ),
        (
            "allow_upstream",
            "--allow-upstream",
            FlagValue::Append(&args.allow_upstream),
        ),
        ("index", "--index", FlagValue::Store(Some(&args.index), Some("auto"))),
        (
            "gnulib_commit",
            "--gnulib-commit",
            FlagValue::Store(args.gnulib_commit.as_deref(), None),
        ),
        ("annotate", "--annotate", FlagValue::Bool(Some(args.annotate), true)),
        (
            "buildifier",
            "--buildifier",
            FlagValue::Store(Some(&args.buildifier), Some("auto")),
        ),
        (
            "bundled_decisions",
            "--bundled-decisions",
            FlagValue::Store(Some(&args.bundled_decisions), Some("auto")),
        ),
        (
            "decisions",
            "--decisions",
            FlagValue::Store(args.decisions.as_deref(), None),
        ),
        ("dev", "--dev", FlagValue::Bool(Some(args.dev), true)),
        ("bcr", "--bcr", FlagValue::Bool(Some(args.bcr), true)),
        (
            "bcr_version",
            "--bcr-version",
            FlagValue::Store(args.bcr_version.as_deref(), None),
        ),
        (
            "source_url",
            "--source-url",
            FlagValue::Store(args.source_url.as_deref(), None),
        ),
        (
            "integrity",
            "--integrity",
            FlagValue::Store(args.integrity.as_deref(), None),
        ),
        (
            "strip_prefix",
            "--strip-prefix",
            FlagValue::Store(args.strip_prefix.as_deref(), None),
        ),
        (
            "homepage",
            "--homepage",
            FlagValue::Store(args.homepage.as_deref(), None),
        ),
    ]
}

/// The reproduce command as taken at the start of the run, before the flags are adjusted
/// for the work (`--wrap` gains every ported macro, an entry fills in its paths).
pub fn reproduce_command(args: &ConvertArgs) -> String {
    match args.reproduce.as_deref().filter(|cached| !cached.is_empty()) {
        Some(cached) => cached.to_string(),
        None => reproduce_command_now(args),
    }
}

/// The `bazel run` line that reproduces this conversion from a clone of rules_cc_autoconf,
/// for the banner of the generated files: every `convert` flag that differs from its default,
/// in the order the help lists them, so the line can be pasted back as it was run.  Paths
/// under the directory `bazel run` was invoked from are written relative to it, paths under
/// the home directory with `~` (a generated file never carries a user name); with an entry,
/// what the entry supplies is left to it.
fn reproduce_command_now(args: &ConvertArgs) -> String {
    let entry = [&args.bcr_entry, &args.http_archive_entry]
        .iter()
        .any(|flag| flag.as_deref().is_some_and(|value| !value.is_empty()));
    let base = resolve_path(&invocation_dir());

    // A path argument as the banner spells it: an absolute path relative to the invocation
    // directory, or under `~` (the shell expands it; the user name stays out of the file);
    // a URL or a relative path as given.
    let spell = |text: &str| -> String {
        let path = Path::new(text);
        if source_mod::is_url(text) || !path.is_absolute() {
            return text.to_string();
        }
        let resolved = resolve_path(path);
        if let Some(relative) = relative_to(&resolved, &base) {
            let spelled = as_posix(relative);
            return if spelled.is_empty() { ".".to_string() } else { spelled };
        }
        if let Some(home) = std::env::home_dir()
            && let Some(relative) = relative_to(&resolved, &home)
        {
            return format!("~/{}", as_posix(relative));
        }
        text.to_string()
    };

    let mut words: Vec<String> = ["bazel", "run", "//tools/convert", "--", "convert"]
        .iter()
        .map(|word| word.to_string())
        .collect();
    for (dest, flag, value) in convert_actions(args) {
        if UNREPRODUCED.contains(&dest) || (entry && ENTRY_SUPPLIED.contains(&dest)) {
            continue;
        }
        let is_path = PATH_FLAGS.contains(&dest);
        match value {
            FlagValue::Bool(value, constant) => {
                if value == Some(constant) {
                    words.push(flag.to_string());
                }
            }
            FlagValue::Append(items) => {
                for item in items {
                    words.push(flag.to_string());
                    words.push(if is_path { spell(item) } else { item.clone() });
                }
            }
            FlagValue::Store(value, default) => {
                if let Some(value) = value
                    && Some(value) != default
                {
                    words.push(flag.to_string());
                    words.push(if is_path { spell(value) } else { value.to_string() });
                }
            }
        }
    }
    words.iter().map(|word| shell_word(word)).collect::<Vec<_>>().join(" ")
}

static BARE_TILDE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^~/[\w./+-]*$").expect("a valid pattern"));

/// `shlex.quote`, except a plain `~/...` path stays bare so the shell expands it.
fn shell_word(word: &str) -> String {
    if BARE_TILDE_RE.is_match(word) {
        word.to_string()
    } else {
        shlex_quote(word)
    }
}

/// Python's `shlex.quote`: bare when every character is in `[\w@%+=:,./-]` (ASCII), else
/// single-quoted with each `'` spelled `'"'"'`.
fn shlex_quote(word: &str) -> String {
    if word.is_empty() {
        return "''".to_string();
    }
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if word.chars().all(safe) {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', "'\"'\"'"))
}

// -- expand's tree.json ---------------------------------------------------------------

/// A marker tree node as JSON-ready data, for `expand`'s tree.json: a `markers.Text` as
/// `{text, line}`, a `markers.Node` with its children under `items` and `loc`, `args`, `prog`
/// only when set.
fn node_to_dict(tree: &Tree, item: &Item) -> Value {
    match item {
        Item::Text(Text { text, line }) => {
            let mut out = Map::new();
            out.insert("text".to_string(), Value::from(text.as_str()));
            out.insert("line".to_string(), Value::from(*line));
            Value::Object(out)
        }
        Item::Node(node) => {
            let data: &Node = &tree[*node];
            let mut out = Map::new();
            out.insert("kind".to_string(), Value::from(data.kind.as_str()));
            out.insert("id".to_string(), Value::from(data.id));
            out.insert("name".to_string(), Value::from(data.name.as_str()));
            out.insert("line".to_string(), Value::from(data.line));
            out.insert("end_line".to_string(), Value::from(data.end_line));
            if let Some(loc) = data.loc.as_deref().filter(|loc| !loc.is_empty()) {
                out.insert("loc".to_string(), Value::from(loc));
            }
            if !data.args.is_empty() {
                out.insert(
                    "args".to_string(),
                    Value::Array(data.args.iter().map(|arg| Value::from(arg.as_str())).collect()),
                );
            }
            if let Some(prog) = &data.prog {
                out.insert("prog".to_string(), Value::from(prog.as_str()));
            }
            out.insert(
                "items".to_string(),
                Value::Array(data.items.iter().map(|child| node_to_dict(tree, child)).collect()),
            );
            Value::Object(out)
        }
    }
}

/// `json.dumps(value, indent=2)` with its defaults: `ensure_ascii`, `", "` / `": "` separators
/// (the item separator loses its space when indenting), empty containers as `[]` / `{}`.
fn json_dumps(value: &Value, indent: usize, level: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => json_string(text, out),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent * (level + 1)));
                json_dumps(item, indent, level + 1, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(indent * level));
            out.push(']');
        }
        Value::Object(items) => {
            if items.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (key, item)) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent * (level + 1)));
                json_string(key, out);
                out.push_str(": ");
                json_dumps(item, indent, level + 1, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(indent * level));
            out.push('}');
        }
    }
}

/// A JSON string as `json.dumps` writes it with `ensure_ascii=True`.
fn json_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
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
}

// -- the expansion ------------------------------------------------------------------

/// The `*.m4` files of the `--m4-dir` directories, sorted per directory; None without any.
fn m4_files(dirs: &[String]) -> Option<Vec<PathBuf>> {
    if dirs.is_empty() {
        return None;
    }
    let mut files: Vec<PathBuf> = Vec::new();
    for directory in dirs {
        let directory = resolve(directory);
        let mut found: Vec<PathBuf> = std::fs::read_dir(&directory)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .is_some_and(|name| name.to_string_lossy().ends_with(".m4"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        sort_paths(&mut found);
        files.extend(found);
    }
    Some(files)
}

/// Why `_run_expansion` did not produce an expansion: the `ExpandError` the commands report
/// (`error: ...`, exit 1; a sub-configure's "not converted"), or anything else, which the
/// Python would not catch.
enum ExpansionFailure {
    /// `expand_mod.ExpandError`.
    Expand(ExpandError),
    /// Everything else (the sources could not be fetched, the autotools are missing).
    Fatal(CliError),
}

impl From<CliError> for ExpansionFailure {
    fn from(error: CliError) -> Self {
        ExpansionFailure::Fatal(error)
    }
}

/// The instrumented expansion of `src` (`--src` by default), with the work and tool directories
/// `_cleanup` removes.
fn run_expansion(
    args: &mut impl InputArgs,
    src: Option<&Path>,
) -> Result<(Expansion, PathBuf, PathBuf), ExpansionFailure> {
    let src = match src {
        Some(src) => src.to_path_buf(),
        None => source(args)?,
    };
    let tooldir = expand_mod::scratch_root("rccac-autotools").map_err(CliError::other)?;
    let work = expand_mod::scratch_root("rccac-work").map_err(CliError::other)?;
    let autotools = Autotools::new(&tooldir, None).map_err(CliError::from)?;
    let m4 = m4_files(args.m4_dir());
    let expansion = expand_mod::expand(&autotools, &src, &work, m4.as_deref(), args.wrap(), args.wrap_library())
        .map_err(ExpansionFailure::Expand)?;
    Ok((expansion, work, tooldir))
}

/// Remove the expansion's directories; `--keep-work` keeps the work directory and says where.
fn cleanup(args: &impl InputArgs, work: &Path, tooldir: &Path) {
    if args.keep_work() {
        println!("work directory kept: {}", work.display());
    } else {
        rmtree(work);
    }
    rmtree(tooldir);
}

/// The ports for `--inline-checks`, lifted from their BUILD files: those of the checkout
/// `bazel run` started from, else of the one `--index` names (`_ports_workspace`).  The BUILD
/// files are the only source; an entry carries the ports of the tree its rules version names.
pub fn load_ports(args: &ConvertArgs) -> CliResult<PortSnapshot> {
    Ok(PortSnapshot::from_workspace(&ports_workspace(
        args,
        "--inline-checks",
    )?)?)
}

/// `--index`: a workspace path, `snapshot`, `auto` or `none`.
///
/// `auto` scans the checkout `bazel run` was started from and warns when the
/// committed `index.toml` snapshot disagrees with it.
pub fn load_index(spec: &str) -> CliResult<Option<PortIndex>> {
    if spec == "none" {
        return Ok(None);
    }
    if spec == "snapshot" {
        return Ok(Some(PortIndex::from_snapshot(None)?));
    }
    if spec == "auto" {
        if let Some(root) = ports_checkout() {
            let live = PortIndex::from_workspace(&root)?;
            // `except FileNotFoundError, OSError`: a snapshot that cannot be read is no
            // difference; one that does not parse is an error the Python would not catch.
            let differences = match PortIndex::from_snapshot(None) {
                Ok(snapshot) => snapshot.differences(&live),
                Err(crate::index::Error::SnapshotNotFound | crate::index::Error::Io(_)) => Vec::new(),
                Err(error) => return Err(error.into()),
            };
            if !differences.is_empty() {
                println!(
                    "warning: tools/convert/index.toml is stale ({} differences); run `bazel run \
                     //tools/convert:update_index`",
                    differences.len()
                );
            }
            return Ok(Some(live));
        }
        return Ok(Some(PortIndex::from_snapshot(None)?));
    }
    Ok(Some(PortIndex::from_workspace(&resolve(spec))?))
}

/// `shutil.which(name)`: the first executable of that name on `PATH`.
fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let directory = if directory.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            directory
        };
        let candidates: Vec<PathBuf> = if cfg!(windows) {
            let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
            let mut found = vec![directory.join(name)];
            found.extend(
                exts.split(';')
                    .map(|ext| directory.join(format!("{name}{}", ext.to_lowercase()))),
            );
            found
        } else {
            vec![directory.join(name)]
        };
        for candidate in candidates {
            if is_executable(&candidate) {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// `os.access(path, X_OK)` on a regular file.
fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `--buildifier`: `none` for no formatting, `auto` for the one on `PATH`, else the path given.
pub fn find_buildifier(spec: &str) -> Option<String> {
    match spec {
        "none" => None,
        "auto" => which("buildifier"),
        other => Some(other.to_string()),
    }
}

/// A top-level file of this rules_cc_autoconf checkout (`version.bzl`, `MODULE.bazel`): under
/// the directory `bazel run` was invoked from, or in the runfiles.
fn checkout_file(name: &str) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(root) = std::env::var_os("BUILD_WORKSPACE_DIRECTORY").filter(|root| !root.is_empty()) {
        candidates.push(PathBuf::from(root).join(name));
    }
    if let Some(found) = rlocation(&format!("_main/{name}")) {
        candidates.push(found);
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

static VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"VERSION\s*=\s*"([^"]+)""#).expect("a valid pattern"));

/// The rules_cc_autoconf version of this checkout (version.bzl).
pub fn rules_version() -> CliResult<String> {
    if let Some(candidate) = checkout_file("version.bzl")
        && let Some(found) = VERSION_RE.captures(&read_text(&candidate)?)
    {
        return Ok(found[1].to_string());
    }
    Ok("0.0.0".to_string())
}

/// The oldest Bazel this checkout's MODULE.bazel declares it works with (the `>=` entry of
/// its `bazel_compatibility`), which a generated module declares too; None when it declares
/// none.
pub fn rules_bazel_floor() -> CliResult<Option<String>> {
    let Some(candidate) = checkout_file("MODULE.bazel") else {
        return Ok(None);
    };
    let (attrs, _) = modulebazel_mod::existing_module(&candidate);
    let entries = match attrs.get("bazel_compatibility").filter(|text| !text.is_empty()) {
        Some(text) => crate::starlark::literal_eval(text)?,
        None => crate::starlark::Value::List(Vec::new()),
    };
    Ok(entries.as_list().unwrap_or(&[]).iter().find_map(|entry| {
        entry
            .as_str()
            .and_then(|entry| entry.strip_prefix(">="))
            .map(str::to_string)
    }))
}

// -- entries ------------------------------------------------------------------------

/// `--bcr-entry modules/<name>/<version>` or `--http-archive-entry 3rdparty/<name>`: the entry
/// directory supplies what the other flags would.
///
/// The path gives the module name (and, for a registry entry, the version); `source.json`,
/// when the entry has one, gives the archive URL, integrity and strip_prefix (a first run takes
/// `--src` and `--integrity` instead and writes it); `decisions.bzl` in the entry is the
/// decisions file, and the hand-written `BUILD.bazel` files of the module (in `overlay/` for a
/// registry entry) are read for what they declare.  `--out` is a scratch directory for the
/// report and defaults to a temporary one: nothing but the entry's own files lands in the
/// checkout.
fn apply_entry(args: &mut ConvertArgs) -> CliResult<()> {
    let given = |value: &Option<String>| value.as_deref().is_some_and(|value| !value.is_empty());
    args.entry = None;
    if given(&args.bcr_entry) && given(&args.http_archive_entry) {
        return Err(CliError::Exit(
            "--bcr-entry and --http-archive-entry exclude each other".to_string(),
        ));
    }
    if !given(&args.bcr_entry) && !given(&args.http_archive_entry) {
        if !given(&args.src) || !given(&args.out) {
            return Err(CliError::Exit(
                "convert needs --src and --out (or --bcr-entry / --http-archive-entry)".to_string(),
            ));
        }
        return Ok(());
    }
    let entry = match &args.bcr_entry {
        Some(bcr_entry) if !bcr_entry.is_empty() => bcr::entry(&resolve(bcr_entry))?,
        _ => bcr::vendored_entry(&resolve(args.http_archive_entry.as_deref().unwrap_or_default()))?,
    };
    if given(&args.bcr_entry) {
        args.bcr = true;
        args.bcr_version = entry.version.clone();
    }
    if let Some(source) = &entry.source {
        let url = source.url.clone().filter(|url| !url.is_empty());
        if !given(&args.src) {
            args.src = url.clone();
        }
        args.mirror_urls = source.mirror_urls.clone().unwrap_or_default(); // tried when the URL is unreachable
        if !given(&args.source_url) {
            args.source_url = url;
        }
        if !given(&args.integrity) {
            args.integrity = source.integrity.clone().filter(|value| !value.is_empty());
        }
        if !given(&args.strip_prefix) {
            args.strip_prefix = source.strip_prefix.clone().filter(|value| !value.is_empty());
        }
    }
    if !given(&args.src) {
        return Err(CliError::Exit(format!(
            "{} has no source.json yet: pass --src <archive URL> and --integrity",
            entry.directory.display()
        )));
    }
    if !given(&args.source_url) && source_mod::is_url(args.src.as_deref().unwrap_or_default()) {
        args.source_url = args.src.clone();
    }
    if !given(&args.source_url) || !given(&args.integrity) {
        return Err(CliError::Exit(
            "a first run on an entry needs --src <archive URL> (or --source-url) and --integrity".to_string(),
        ));
    }
    if !given(&args.decisions) {
        args.decisions = Some(entry.decisions().to_string_lossy().into_owned());
    }
    if let Some(registry) = &entry.registry {
        // An entry's edges to the registry's other tool modules (bison, flex, m4) point at the
        // newest version the checkout holds, so that a set cut together depends on itself.

        // Newest of the same upstream release: a registry re-cut (`.bcr.N`) is taken, another
        // upstream version only for the modules `--allow-upstream` names.
        let allow_upstream: IndexSet<String> = args.allow_upstream.iter().cloned().collect();
        let allowed: Vec<&str> = allow_upstream.iter().map(String::as_str).collect();
        let tools: IndexMap<String, String> = modulebazel_mod::modules()
            .into_iter()
            .filter(|(_, module)| {
                (module.role == "tool" || module.role == "loaded") && module.version.contains(".bcr.")
            })
            .map(|(name, module)| (name, module.version))
            .collect();
        for (name, version) in bcr::newest_versions(registry, tools.keys(), Some(&tools), &allowed)? {
            modulebazel_mod::pin_module_version(&name, &version);
        }
        // The registry libraries likewise (gmp for mpc): the checkout's newest over the snapshot's.
        // A library the entry already pins (its MODULE.bazel, or the previous version's for a
        // fresh `.bcr.N`) keeps that upstream release rather than the table's: ppp stays on
        // openssl 3.5.5 after the table moved to 4.0.1.  The table's version serves the
        // libraries the entry never pinned.
        let mut held: IndexMap<String, String> = IndexMap::new();
        for library in libraries_mod::table().values() {
            held.insert(library.module.clone(), library.version.clone());
        }
        let pinned = bcr::entry_pins(&entry)?;
        let current: IndexMap<String, String> = held
            .iter()
            .map(|(name, version)| {
                (
                    name.clone(),
                    pinned.get(name).cloned().unwrap_or_else(|| version.clone()),
                )
            })
            .collect();
        libraries_mod::pin_versions(&bcr::newest_versions(registry, held.keys(), Some(&current), &allowed)?);
        let mut depends_on: IndexMap<String, String> = tools.clone();
        depends_on.extend(current.iter().map(|(name, version)| (name.clone(), version.clone())));
        let mut bumps: Vec<(String, String)> = bcr::upstream_bumps(registry, &depends_on)?.into_iter().collect();
        bumps.sort();
        for (name, version) in bumps {
            if !allow_upstream.contains(&name) {
                eprintln!(
                    "note: the registry has {name} {version}, another upstream release than the {} this entry \
                     depends on; pass --allow-upstream {name} to take it",
                    depends_on[&name]
                );
            }
        }
    }
    // A new entry has no overlay yet; the conversion writes into it either way.
    mkdir_p(&entry.overlay())?;
    if !given(&args.out) {
        // A stable scratch directory per entry, so the report is where the last run left it.
        let scratch = std::env::temp_dir().join(format!(
            "convert-{}-{}",
            entry.name,
            entry.version.as_deref().filter(|v| !v.is_empty()).unwrap_or("vendored")
        ));
        mkdir_p(&scratch)?;
        args.out = Some(scratch.to_string_lossy().into_owned());
    }
    args.entry = Some(entry);
    Ok(())
}

/// Where the hand-written BUILD.bazel files of the generated packages live: a registry
/// entry's overlay, else the output directory.  None when the run writes no such file: an
/// http_archive entry, whose one BUILD file is all generated, and `--bcr` without an entry,
/// whose overlay is known once the module is.
fn hand_root(args: &ConvertArgs, out: &Path) -> Option<PathBuf> {
    if args.http_archive_entry.as_deref().is_some_and(|v| !v.is_empty()) || (args.bcr && args.entry.is_none()) {
        return None;
    }
    Some(match &args.entry {
        Some(entry) => entry.overlay(),
        None => out.to_path_buf(),
    })
}

/// A generated package's hand-written BUILD text, read before the conversion.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HandBuild {
    /// The text; empty when the package has none yet.
    pub text: String,
    /// The file names read, for the report (`BUILD.bazel`; the earlier layout's additive file).
    pub source: String,
}

impl HandBuild {
    /// A hand-written BUILD read from `source`.
    pub fn new(text: impl Into<String>, source: impl Into<String>) -> Self {
        HandBuild {
            text: text.into(),
            source: source.into(),
        }
    }
}

/// The layout before autoconf.bzl kept the hand-written part in this file beside a generated
/// BUILD.bazel.  Read and moved by `_migrate_additions`; remove both together.
const ADDITIONS_NAME: &str = "BUILD.additions.bazel";

/// The hand-written text of a generated package's directory: its `BUILD.bazel` unless that
/// is the converter's (the earlier layout's generated file, read as absent), with the earlier
/// layout's additive file after it.
fn hand_build(directory: &Path) -> CliResult<HandBuild> {
    let mut texts: Vec<String> = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    for name in [bzl::BUILD_NAME, ADDITIONS_NAME] {
        let path = directory.join(name);
        if path.is_file() && !(name == bzl::BUILD_NAME && ownership::is_owned(&path)) {
            texts.push(read_text(&path)?);
            names.push(name);
        }
    }
    Ok(HandBuild::new(texts.join("\n\n"), names.join(", ")))
}

/// The hand-written text of every package the conversion generates into, by package path
/// ("" for the root), read before the conversion: the root, and each directory under `root`
/// an earlier run generated into (it holds an `autoconf.bzl`, or the earlier layout's generated
/// `BUILD.bazel` or additive file); a sub-configure's is known only after the root converts.
pub fn hand_builds(root: Option<&Path>) -> CliResult<IndexMap<String, HandBuild>> {
    let Some(root) = root else {
        return Ok(IndexMap::new());
    };
    let mut directories: Vec<PathBuf> = vec![root.to_path_buf()];
    directories.extend(
        rglob(root, bzl::BZL_NAME)
            .iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf)),
    );
    directories.extend(
        rglob(root, ADDITIONS_NAME)
            .iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf)),
    );
    directories.extend(
        rglob(root, bzl::BUILD_NAME)
            .iter()
            .filter(|p| ownership::is_owned(p))
            .filter_map(|p| p.parent().map(Path::to_path_buf)),
    );
    directories.sort();
    directories.dedup();
    sort_paths(&mut directories);
    let mut out: IndexMap<String, HandBuild> = IndexMap::new();
    for directory in &directories {
        let path = if directory == root {
            String::new()
        } else {
            relative_to(directory, root).map(as_posix).unwrap_or_default()
        };
        out.insert(path, hand_build(directory)?);
    }
    out.retain(|_, hand| !hand.source.is_empty());
    Ok(out)
}

/// The packages below `root` with a BUILD file (an overlay's `tests/`, a sub-configure's),
/// by path: nothing generated for the root may be an output under them.
pub fn hand_packages(root: Option<&Path>) -> IndexSet<String> {
    let mut out: IndexSet<String> = IndexSet::new();
    let Some(root) = root.filter(|root| root.is_dir()) else {
        return out;
    };
    let mut builds = rglob(root, "BUILD.bazel");
    builds.extend(rglob(root, "BUILD"));
    for build in builds {
        let package = build
            .parent()
            .and_then(|parent| relative_to(parent, root))
            .map(as_posix)
            .unwrap_or_default();
        let package = if package.is_empty() { ".".to_string() } else { package };
        if package != "." {
            out.insert(package);
        }
    }
    out
}

/// Drop the generated targets the package's hand-written BUILD.bazel declares itself, and
/// report them.
fn omit_replaced(package: &mut Package, hand: &HandBuild, report_lines: &mut Vec<String>) -> Vec<String> {
    let replaced = if hand.text.is_empty() {
        Vec::new()
    } else {
        let names: IndexSet<String> = emit::rule_names(&hand.text).into_iter().collect();
        emit::omit_replaced(package, &names, &hand.text)
    };
    if !replaced.is_empty() {
        let where_ = if package.path.is_empty() {
            hand.source.clone()
        } else {
            format!("{}/{}", package.path, hand.source)
        };
        report_lines.extend([
            String::new(),
            format!("## Targets replaced by {where_}"),
            String::new(),
            "The generated rule of each is left out of autoconf.bzl; the one in BUILD.bazel stands under the same \
             name."
                .to_string(),
            String::new(),
        ]);
        report_lines.extend(replaced.iter().map(|n| format!("- `{n}`")));
    }
    replaced
}

// -- convert ------------------------------------------------------------------------

/// `convert`: expand the project's configure.ac with the instrumented autoconf, then translate
/// either the whole project into one package (project mode, the default) or the selected m4
/// files into per-file packages (--only); write the BUILD files and the report.
pub fn cmd_convert(args: &mut ConvertArgs) -> CliResult<i32> {
    apply_entry(args)?;
    args.reproduce = Some(reproduce_command_now(args)); // as given, before the flags below are adjusted
    let out = resolve(args.out.as_deref().unwrap_or_default());
    if args.entry.is_none() {
        let held: Vec<(String, String)> = libraries_mod::table()
            .values()
            .map(|library| (library.module.clone(), library.version.clone()))
            .collect();
        let kept = output_pins(&modulebazel_mod::bazel_dep_versions(&out.join("MODULE.bazel")), &held);
        for (module, version) in &kept {
            eprintln!("note: {module} stays on {version}, the release the output directory's MODULE.bazel depends on");
        }
        libraries_mod::pin_versions(&kept);
    }
    let index = load_index(&args.index)?;
    let ports = if args.inline_checks {
        Some(load_ports(args)?)
    } else {
        None
    };
    // Library macros with a port are recorded as calls so they become deps;
    // in project mode every public autoconf macro is, so that the internals
    // of AC_PROG_CC and friends do not pass for the project's own checks.
    let mut wraps: Vec<String> = args.wrap.clone();
    if let Some(index) = &index {
        wraps.extend(
            index
                .ports
                .iter()
                .filter(|p| p.package.starts_with("autoconf/macros/"))
                .map(|p| p.basename().to_string()),
        );
    }
    args.wrap = wraps;
    let layout = match args.layout.as_deref().filter(|layout| !layout.is_empty()) {
        Some(layout) => layout.to_string(),
        None if !args.only.is_empty() => "per-file".to_string(),
        None => "package".to_string(),
    };
    args.wrap_library = layout == "package" && args.only.is_empty();
    let (expansion, work, tooldir) = match run_expansion(args, None) {
        Ok(found) => found,
        Err(ExpansionFailure::Expand(error)) => {
            eprintln!("error: {error}");
            return Ok(1);
        }
        Err(ExpansionFailure::Fatal(error)) => return Err(error),
    };
    let outcome = (|| -> CliResult<i32> {
        let tree = markers::parse(&expansion.read().map_err(CliError::other)?).map_err(CliError::other)?;
        if args.wrap_library {
            return convert_project(args, &out, &expansion, tree, index.as_ref(), ports.as_ref());
        }
        convert_files(args, &out, &expansion, tree, index, &work, &layout)
    })();
    cleanup(args, &work, &tooldir);
    outcome
}

/// Outside a registry entry: the libraries the output directory's MODULE.bazel (`pinned`)
/// depends on at another upstream release than the table's (`held`, module and version), which
/// a rerun keeps as an entry keeps its own (`bcr::entry_pins`): BIND 9.11 on openssl 3.5.5
/// although the table moved to 4.0.1.  The same upstream release takes the table's `.bcr.N`.
fn output_pins(pinned: &IndexMap<String, String>, held: &[(String, String)]) -> IndexMap<String, String> {
    held.iter()
        .filter_map(|(module, version)| {
            let kept = pinned.get(module)?;
            (libraries_mod::upstream_version(kept) != libraries_mod::upstream_version(version))
                .then(|| (module.clone(), kept.clone()))
        })
        .collect()
}

/// Per-file mode: the AC_DEFUNs of the selected m4 files (`--only`, else every m4 file and
/// configure.ac) translated into packages, written with the report.
fn convert_files(
    args: &mut ConvertArgs,
    out: &Path,
    expansion: &Expansion,
    tree: Tree,
    index: Option<PortIndex>,
    work: &Path,
    layout: &str,
) -> CliResult<i32> {
    let mut m4_sources: IndexMap<String, String> = IndexMap::new();
    for relative in &expansion.m4_files {
        let path = work.join(relative);
        if path.is_file() {
            m4_sources.insert(relative.clone(), read_text_replace(&path)?);
        }
    }
    m4_sources.insert(
        file_name(&expansion.configure_ac),
        read_text_replace(&expansion.configure_ac)?,
    );

    let selected: IndexSet<String> = if args.only.is_empty() {
        let mut selected: IndexSet<String> = expansion.m4_files.iter().cloned().collect();
        selected.insert(file_name(&expansion.configure_ac));
        selected
    } else {
        args.only.iter().cloned().collect()
    };
    let in_repo = args.in_repo().unwrap_or(layout == "per-file");
    let repo = if in_repo { "" } else { "@rules_cc_autoconf" };
    let options = Options {
        repo: repo.to_string(),
        in_repo,
        layout: layout.to_string(),
        package_prefix: args.package_prefix.clone(),
        gnulib_commit: args.gnulib_commit.clone(),
    };
    let decisions_path = decisions_path(args, out);
    let decisions = Decisions::load(Some(&decisions_path))?;
    let mut translator = Translator::new(tree, index, &selected, &m4_sources, options, None, Some(decisions));
    let mut packages = translator.translate()?;

    let buildifier = find_buildifier(&args.buildifier);
    let mut written: Vec<PathBuf> = Vec::new();
    for package in &mut packages {
        let directory = if package.path.is_empty() {
            out.to_path_buf()
        } else {
            out.join(&package.path)
        };
        mkdir_p(&directory)?;
        let build = directory.join("BUILD.bazel");
        if !args.annotate {
            emit::strip_annotations(package);
        }
        write_build(&build, package, repo, in_repo, buildifier.as_deref())?;
        written.push(build);
    }

    let report = &translator.report;
    let mut lines: Vec<String> = Vec::new();
    if !report.inlined.is_empty() {
        let mut inlined: Vec<&String> = report.inlined.iter().collect();
        inlined.sort();
        lines.extend(["", "## Macros expanded inline", ""].map(str::to_string));
        lines.extend(inlined.iter().map(|n| format!("- {n}")));
    }
    if !report.notes.is_empty() {
        lines.extend(["", "## Notes", ""].map(str::to_string));
        lines.extend(report.notes.iter().map(|n| format!("- {n}")));
    }
    let title = format!("converting {}", file_name(&source(args)?));
    let command = reproduce_command(args);
    write_report(
        out,
        expansion,
        &translator.tree.warnings,
        &lines,
        &written,
        &mut translator.decisions,
        &decisions_path,
        &title,
        Some(&command),
    )
}

/// `text` formatted by buildifier as a file of `kind` (`build`, `bzl`); as given without one.
fn format(buildifier: Option<&str>, text: &str, kind: &str) -> CliResult<String> {
    let Some(buildifier) = buildifier.filter(|b| !b.is_empty()) else {
        return Ok(text.to_string());
    };
    let mut child = Process::new(buildifier)
        .arg(format!("-type={kind}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| CliError::io(Path::new(buildifier), error))?;
    let input = text.as_bytes().to_vec();
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child
        .wait_with_output()
        .map_err(|error| CliError::io(Path::new(buildifier), error))?;
    let _ = writer.join();
    let stdout = universal_newlines(&String::from_utf8_lossy(&output.stdout));
    if output.status.success() && !stdout.is_empty() {
        Ok(stdout)
    } else {
        Ok(text.to_string())
    }
}

/// Render `package` into `build` as a BUILD file (per-file mode, an http_archive entry).
fn write_build(build: &Path, package: &Package, repo: &str, in_repo: bool, buildifier: Option<&str>) -> CliResult<()> {
    write_text(
        build,
        &format(buildifier, &emit::render_package(package, repo, in_repo), "build")?,
    )
}

static FORMER_MACRO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?m)^{}\(", bzl::FORMER_MACRO)).expect("a valid pattern"));

/// Project mode: the package's generated targets as `autoconf.bzl`, formatted twice: as a
/// BUILD file first, where buildifier expands every rule call and sorts the lists it sorts,
/// then as the .bzl file the statements move into.  A hand-written BUILD.bazel (`hand_text`)
/// that still calls the macro by its former name gets an alias, and the report says so.
fn write_targets(
    directory: &Path,
    package: &Package,
    buildifier: Option<&str>,
    replaced: &[String],
    hand_text: &str,
    report_lines: &mut Vec<String>,
) -> CliResult<PathBuf> {
    let former = FORMER_MACRO_RE.is_match(hand_text);
    if former {
        let shown = if package.path.is_empty() {
            String::new()
        } else {
            format!("{}/", package.path)
        };
        report_lines.push(format!(
            "- `{shown}{}` calls `{}()`, the macro's former name: `{}` keeps it as an alias of `{}()`; switch the \
             load and the call to `{}`",
            bzl::BUILD_NAME,
            bzl::FORMER_MACRO,
            bzl::BZL_NAME,
            bzl::MACRO,
            bzl::MACRO
        ));
    }
    let text = format(
        buildifier,
        &emit::render_package(package, bzl::RULES_REPO, false),
        "build",
    )?;
    let text = format(buildifier, &bzl::to_bzl(&text, replaced, former)?, "bzl")?;
    let path = directory.join(bzl::BZL_NAME);
    write_text(&path, &text)?;
    Ok(path)
}

/// After the generated files are placed: a generated package without a hand-written
/// `BUILD.bazel` gets the stub that loads `autoconf.bzl`, one with the earlier layout's
/// additive file gets it moved in, and one whose BUILD.bazel does not call the macro is
/// reported.  Returns the files written.
pub fn place_hand_builds(
    root: &Path,
    packages: &[String],
    report_lines: &mut Vec<String>,
    buildifier: Option<&str>,
) -> CliResult<Vec<PathBuf>> {
    let mut written: Vec<PathBuf> = Vec::new();
    let mut moved: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for package_path in packages {
        let directory = if package_path.is_empty() {
            root.to_path_buf()
        } else {
            root.join(package_path)
        };
        let build = directory.join(bzl::BUILD_NAME);
        if build.is_file() && ownership::is_owned(&build) {
            std::fs::remove_file(&build).map_err(|error| CliError::io(&build, error))?; // the earlier layout's generated BUILD.bazel
        }
        if directory.join(ADDITIONS_NAME).is_file() {
            moved.push(migrate_additions(&directory, package_path, buildifier)?);
            written.push(build);
        } else if !build.is_file() {
            write_text(&build, &format(buildifier, &bzl::build_file("", &[], &[]), "build")?)?;
            written.push(build);
        } else if !bzl::MACRO_CALL_RE.is_match(&read_text(&build)?) {
            missing.push(if package_path.is_empty() {
                bzl::BUILD_NAME.to_string()
            } else {
                format!("{package_path}/{}", bzl::BUILD_NAME)
            });
        }
    }
    if !moved.is_empty() {
        report_lines.extend([
            String::new(),
            "## Hand-written files moved".to_string(),
            String::new(),
            format!(
                "The hand-written BUILD file of a generated package is its `{}`, which loads the generated `{}` \
                 beside it; the additive file of the earlier layout was moved into it, its loads merged.",
                bzl::BUILD_NAME,
                bzl::BZL_NAME
            ),
            String::new(),
        ]);
        report_lines.extend(moved.iter().map(|line| format!("- {line}")));
    }
    if !missing.is_empty() {
        report_lines.extend([
            String::new(),
            format!("## BUILD files that do not call {}()", bzl::MACRO),
            String::new(),
            format!(
                "These hand-written files stand where the conversion writes an `{}`; add `load(\":{}\", \"{}\")` \
                 and a call of it, or the generated targets are not declared.",
                bzl::BZL_NAME,
                bzl::BZL_NAME,
                bzl::MACRO
            ),
            String::new(),
        ]);
        report_lines.extend(missing.iter().map(|f| format!("- `{f}`")));
    }
    Ok(written)
}

/// The layout before `autoconf.bzl`, read once more: the package's additive file becomes
/// (or joins) its `BUILD.bazel`, loads merged, the top-level constants it reads loaded from
/// `autoconf.bzl` and the loads it leaned on the generated file for copied in; the additive
/// file is removed.  Returns the report line, which names the constants it reads that live
/// inside the macro and have to be declared by hand.
fn migrate_additions(directory: &Path, package_path: &str, buildifier: Option<&str>) -> CliResult<String> {
    let build = directory.join(bzl::BUILD_NAME);
    let additions = directory.join(ADDITIONS_NAME);
    let mut texts: Vec<String> = Vec::new();
    for path in [&build, &additions] {
        if path.is_file() {
            texts.push(read_text(path)?);
        }
    }
    let text = texts.join("\n\n");
    let bzl_text = read_text(&directory.join(bzl::BZL_NAME))?;
    let (top, inner) = bzl::assigned_names(&bzl_text)?;
    let used = bzl::names_used(&text);
    let mut symbols: Vec<String> = used.intersection(&top).cloned().collect();
    symbols.sort();
    write_text(
        &build,
        &format(
            buildifier,
            &bzl::build_file(&text, &symbols, &bzl::loads_needed(&text, &bzl_text)),
            "build",
        )?,
    )?;
    std::fs::remove_file(&additions).map_err(|error| CliError::io(&additions, error))?;
    let shown = if package_path.is_empty() {
        String::new()
    } else {
        format!("{package_path}/")
    };
    let mut line = format!("`{shown}{ADDITIONS_NAME}` into `{shown}{}`", bzl::BUILD_NAME);
    let mut inside: Vec<String> = used.intersection(&inner).cloned().collect();
    inside.sort();
    if !inside.is_empty() {
        line.push_str(&format!(
            "; it reads {}, which {} defines inside {}(): declare them in {}",
            inside.join(", "),
            bzl::BZL_NAME,
            bzl::MACRO,
            bzl::BUILD_NAME
        ));
    }
    Ok(line)
}

/// Write `files` (path relative to `directory` -> content); the paths written.
fn write_extra_files(directory: &Path, files: &IndexMap<String, String>) -> CliResult<Vec<PathBuf>> {
    let mut written: Vec<PathBuf> = Vec::new();
    for (name, content) in files {
        let path = directory.join(name);
        if let Some(parent) = path.parent() {
            mkdir_p(parent)?;
        }
        write_text(&path, content)?;
        written.push(path);
    }
    Ok(written)
}

/// The MODULE.bazel the conversion will replace: the overlay's for a registry entry (the
/// version directory's when the overlay has none yet), the output directory's otherwise.
fn destination_module(args: &ConvertArgs, out: &Path) -> PathBuf {
    if let Some(entry) = &args.entry
        && entry.version.is_some()
    {
        let overlay = entry.overlay().join("MODULE.bazel");
        return if overlay.is_file() {
            overlay
        } else {
            entry.directory.join("MODULE.bazel")
        };
    }
    out.join("MODULE.bazel")
}

/// `--http-archive-entry`: the root BUILD file goes to the entry as `BUILD.<name>.bazel`, the
/// archive to `source.json`, and the report gets the MODULE.bazel lines the consumer adds.  An
/// `http_archive` injects one BUILD file, so a conversion that wrote more (a sub-configure
/// package, a config.h.in, vendored ports) stops here:
/// that project is rendered into its tree instead, see docs/src/convert.md.  Returns the report
/// lines and the files placed in the entry.
fn http_archive_entry(
    args: &ConvertArgs,
    staging: &Path,
    result: &ProjectResult,
    build: &Path,
) -> CliResult<(Vec<String>, Vec<PathBuf>)> {
    let entry = args.entry.as_ref().expect("an http_archive entry was applied");
    let mut all = Vec::new();
    walk(staging, &mut all);
    let mut extra: Vec<String> = all
        .iter()
        .filter(|p| p.is_file() && p.as_path() != build && p.file_name().is_some_and(|n| n != "MODULE.bazel"))
        .filter_map(|p| relative_to(p, staging).map(as_posix))
        .collect();
    extra.sort();
    if !extra.is_empty() {
        return Err(CliError::Exit(format!(
            "{}: the conversion writes more than one BUILD file ({}), which an http_archive cannot inject; render \
             it into the project tree instead (docs/src/convert.md, \"Rendering into the project\")",
            entry.name,
            extra.join(", ")
        )));
    }
    let build_file = ownership::place(
        &entry.directory.join(format!("BUILD.{}.bazel", entry.name)),
        &read_text(build)?,
    )?;
    let strip_prefix = match args.strip_prefix.as_deref().filter(|s| !s.is_empty()) {
        Some(strip_prefix) => strip_prefix.to_string(),
        None => format!(
            "{}-{}",
            if result.tarname.is_empty() {
                &result.name
            } else {
                &result.tarname
            },
            result.version
        ),
    };
    let source_url = args.source_url.as_deref().unwrap_or_default();
    let integrity = args.integrity.as_deref().unwrap_or_default();
    bcr::write_source_json(&entry.directory, source_url, integrity, &strip_prefix)?;
    let placed = vec![build_file.clone(), entry.directory.join("source.json")];
    let deps: Vec<String> = result
        .module_bazel
        .lines()
        .filter(|line| line.starts_with("bazel_dep(") && !line.contains("rules_cc_autoconf"))
        .map(str::to_string)
        .collect();
    let base = resolve_path(&invocation_dir());
    let label = match relative_to(&entry.directory, &base) {
        Some(relative) => format!("//{}:{}", as_posix(relative), file_name(&build_file)),
        None => format!("//<path to {}>:{}", file_name(&entry.directory), file_name(&build_file)),
    };
    let snippet = bcr::http_archive_snippet(&entry.name, source_url, integrity, &strip_prefix, &label, &deps);
    println!("MODULE.bazel of the consumer (besides bazel_dep on rules_cc_autoconf):\n\n{snippet}");
    Ok((
        vec![
            String::new(),
            "## MODULE.bazel of the consumer".to_string(),
            String::new(),
            "Besides `bazel_dep(name = \"rules_cc_autoconf\", ...)`:".to_string(),
            String::new(),
            "```python".to_string(),
            snippet.trim_end_matches('\n').to_string(),
            "```".to_string(),
        ],
        placed,
    ))
}

/// The programs emitted with `tags = ["manual"]`, and a whole package tagged so because its
/// sub-configure's `subdir:` decision is MANUAL or undecided, so a reviewer sees what `//...`
/// leaves out.  `state` and `manual_package` are the `ProjectResult`'s (the tests pass a state
/// alone).
pub fn manual_programs_section(
    state: Option<&ProjectState>,
    manual_package: Option<&str>,
    package_path: &str,
) -> Vec<String> {
    let manual: &[(String, String)] = state.map(|state| state.manual_programs.as_slice()).unwrap_or(&[]);
    if manual.is_empty() && manual_package.is_none() {
        return Vec::new();
    }
    let where_ = if package_path.is_empty() {
        String::new()
    } else {
        format!(" in {package_path}")
    };
    let mut lines: Vec<String> = vec![
        String::new(),
        format!("## Targets tagged manual{where_}"),
        String::new(),
        "configure builds these only when a probe holds. A target's existence cannot depend on a".to_string(),
        "probe result, so they are defined but left out of `//...`; tests that use them should carry".to_string(),
        "`target_compatible_with` for the platforms they build on. To build one in `//...`, decide".to_string(),
        "the key given with the platforms (a label list), or `decision.ALWAYS` / `decision.NEVER`.".to_string(),
        String::new(),
    ];
    if let Some(manual_package) = manual_package {
        lines.push(format!("- every C/C++ target of this package: {manual_package}"));
    }
    let mut sorted: Vec<&(String, String)> = manual.iter().collect();
    sorted.sort();
    lines.extend(
        sorted
            .iter()
            .map(|(name, why)| format!("- `{name}` ({why}): `program:{name}`")),
    );
    lines
}

/// `_manual_programs_section(result, package_path)` on a `ProjectResult`.
fn manual_programs_of(result: &ProjectResult, package_path: &str) -> Vec<String> {
    manual_programs_section(result.state.as_ref(), result.manual_package.as_deref(), package_path)
}

/// Write CONVERSION_REPORT.md (and the decisions skeleton at `decisions_path`); the exit code:
/// 3 while decisions are missing.  The outputs are written either way, for a look at the project,
/// but a conversion is complete only when decisions.bzl, the one reviewed file, answers every
/// question.
#[allow(clippy::too_many_arguments)]
fn write_report(
    out: &Path,
    expansion: &Expansion,
    tree_warnings: &[String],
    report_lines: &[String],
    written: &[PathBuf],
    decisions: &mut Decisions,
    decisions_path: &Path,
    title: &str,
    command: Option<&str>,
) -> CliResult<i32> {
    let mut lines: Vec<String> = vec![
        "# Conversion report".to_string(),
        String::new(),
        "Generated, like BUILD.bazel and MODULE.bazel next to it; decisions.bzl is the one".to_string(),
        "hand-maintained file. To regenerate, from a clone of rules_cc_autoconf:".to_string(),
        String::new(),
        format!("    {}", command.filter(|c| !c.is_empty()).unwrap_or(DEFAULT_COMMAND)),
        String::new(),
    ];
    lines.push(format!("- configure.ac: {}", expansion.configure_ac.display()));
    lines.push(format!("- m4 files: {}", expansion.m4_files.len()));
    lines.push(format!("- files written: {}", written.len()));
    if let Some(source) = decisions.source.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("- decisions: {source}"));
    }
    let pending = decisions.pending.len();
    if pending > 0 {
        let added = decisions.write_needed(decisions_path, Some(title), &rules_version()?)?;
        lines.extend([
            String::new(),
            format!("## Decisions required ({pending})"),
            String::new(),
            "The constructs below have no mechanical translation and were left out. Decide each".to_string(),
            format!(
                "key in `{}` (the migration guide, {MIGRATION_GUIDE}, is the reference",
                decisions_path.display()
            ),
            format!(
                "for how each construct maps) and run the same command again; an entry left `UNDECIDED` is an \
                 error on that run{}",
                if added.is_empty() {
                    ".".to_string()
                } else {
                    format!(
                        " ({} new entries were added with `UNDECIDED` as the value).",
                        added.len()
                    )
                }
            ),
            String::new(),
        ]);
        lines.extend(decisions.report_lines());
    }
    if !decisions.inherited.is_empty() {
        lines.extend([
            String::new(),
            format!("## Decisions inherited ({})", decisions.inherited.len()),
            String::new(),
            format!(
                "Answered by the decisions bundled with the ports ({}),",
                decisions
                    .shared
                    .as_ref()
                    .map(|shared| shared.source.clone().unwrap_or_else(|| "None".to_string()))
                    .unwrap_or_default()
            ),
            "the questions every gnulib project raises; an entry for the key in the project's own file overrides."
                .to_string(),
            String::new(),
        ]);
        lines.extend(decisions.inherited_lines());
    }
    if !decisions.defaulted.is_empty() {
        lines.extend([
            String::new(),
            format!("## Decisions taken by default ({})", decisions.defaulted.len()),
            String::new(),
            "Keys the table has no entry for that `DEFAULTS` answered by kind; an entry for a key".to_string(),
            "overrides its kind's default.".to_string(),
            String::new(),
        ]);
        lines.extend(decisions.defaulted_lines());
    }
    let unused = decisions.unused();
    if !unused.is_empty() {
        lines.extend(["", "## Unused decisions", ""].map(str::to_string));
        lines.extend(unused.iter().map(|k| format!("- `{k}`")));
    }
    lines.extend(report_lines.iter().cloned());
    if !expansion.warnings.is_empty() || !tree_warnings.is_empty() {
        lines.extend(["", "## Tool warnings", ""].map(str::to_string));
        lines.extend(
            expansion
                .warnings
                .iter()
                .chain(tree_warnings.iter())
                .map(|w| format!("- {w}")),
        );
    }
    mkdir_p(out)?;
    write_text(&out.join("CONVERSION_REPORT.md"), &format!("{}\n", lines.join("\n")))?;
    for path in written {
        println!("wrote {}", path.display());
    }
    println!("report: {}", out.join("CONVERSION_REPORT.md").display());
    if pending > 0 {
        eprintln!(
            "{pending} decision(s) required; answer every UNDECIDED entry in {} and rerun",
            decisions_path.display()
        );
        return Ok(3);
    }
    Ok(0)
}

/// The decisions bundled with the ports, relative to the rules_cc_autoconf checkout.
pub const BUNDLED_DECISIONS: &str = "gnulib/m4/decisions.bzl";

/// The bundled decisions (`--bundled-decisions`): a file, `none`, or by default the checkout's
/// `gnulib/m4/decisions.bzl`, through the runfiles when the converter runs from elsewhere.
fn bundled_decisions(args: &ConvertArgs) -> CliResult<Option<Decisions>> {
    let spec = args.bundled_decisions.as_str();
    if spec == "none" {
        return Ok(None);
    }
    if spec != "auto" {
        return Ok(Some(Decisions::load(Some(&resolve(spec)))?));
    }
    if let Some(root) = ports_checkout()
        && root.join(BUNDLED_DECISIONS).is_file()
    {
        return Ok(Some(Decisions::load(Some(&root.join(BUNDLED_DECISIONS)))?));
    }
    match rlocation(&format!("_main/{BUNDLED_DECISIONS}")).filter(|found| found.is_file()) {
        Some(found) => Ok(Some(Decisions::load(Some(&found))?)),
        None => Ok(None),
    }
}

/// The rules_cc_autoconf checkout whose ports `flag` copies or inlines: the one `bazel run`
/// started from, else `--index <path>`.
fn ports_workspace(args: &ConvertArgs, flag: &str) -> CliResult<PathBuf> {
    if let Some(root) = ports_checkout() {
        return Ok(root);
    }
    if !["auto", "snapshot", "none"].contains(&args.index.as_str()) && resolve(&args.index).join("gnulib/m4").is_dir() {
        return Ok(resolve(&args.index));
    }
    Err(CliError::Exit(format!(
        "{flag} needs the rules_cc_autoconf checkout the ports come from: run the converter from it with `bazel \
         run`, or pass --index <path-to-checkout>"
    )))
}

/// The package the converted tree is rooted at, for the visibility of what it keeps to itself:
/// "" for a registry or http_archive entry and for an output directory that is a module root;
/// the directory's path within the workspace when `--out` renders into a subdirectory of a
/// larger Bazel workspace (a vendored tree), so the confinement is `//<dir>:__subpackages__`.
fn root_package(args: &ConvertArgs, out: &Path) -> String {
    if args.entry.is_some() {
        return String::new();
    }
    let resolved = resolve_path(out);
    for ancestor in resolved.ancestors().skip(1) {
        if ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"]
            .iter()
            .any(|marker| ancestor.join(marker).is_file())
        {
            return relative_to(&resolved, ancestor).map(as_posix).unwrap_or_default();
        }
    }
    String::new()
}

/// `--vendor-ports`: rewrite the package to use copies of its ports, written under the module root.
fn vendor_ports(
    args: &ConvertArgs,
    result: &mut ProjectResult,
    index: Option<&PortIndex>,
    out: &Path,
) -> CliResult<Vec<PathBuf>> {
    if !args.vendor_ports {
        return Ok(Vec::new());
    }
    let Some(index) = index else {
        return Err(CliError::Exit(
            "--vendor-ports needs the port index (not --index none)".to_string(),
        ));
    };
    let workspace = ports_workspace(args, "--vendor-ports")?;
    let confined = project_mod::confined_visibility(&root_package(args, out), true);
    let vendored = vendor::vendor_ports(
        &mut result.package,
        result.state.as_ref(),
        index,
        &workspace,
        &rules_version()?,
        &confined,
    );
    result.notes.extend(vendored.notes.iter().cloned());
    result.module_bazel = vendor::ensure_module_deps(&result.module_bazel, &vendored.files);
    write_extra_files(out, &vendored.files)
}

/// Project mode: the root package from `project.convert_project`, written as `autoconf.bzl`
/// (formatted with buildifier when available) beside the hand-written BUILD.bazel that loads
/// it, and MODULE.bazel, plus the report and, when decisions are required, the decisions
/// skeleton.
fn convert_project(
    args: &mut ConvertArgs,
    out: &Path,
    expansion: &Expansion,
    tree: Tree,
    index: Option<&PortIndex>,
    ports: Option<&PortSnapshot>,
) -> CliResult<i32> {
    let mut dev_override: Option<String> = None;
    if args.dev {
        dev_override = std::env::var_os("BUILD_WORKSPACE_DIRECTORY")
            .filter(|root| !root.is_empty())
            .map(|root| as_posix(&resolve_path(Path::new(&root))));
    }
    let decisions_path = decisions_path(args, out);
    let mut decisions = Decisions::load(Some(&decisions_path))?;
    decisions.shared = bundled_decisions(args)?.map(Box::new);
    let hand_root = hand_root(args, out);
    let hand = hand_builds(hand_root.as_deref())?;
    // The hand-written BUILD files' loads name modules of the generated MODULE.bazel; the root's
    // rule names are what a root `generated:` decision may hand a file to.
    let mut extra_loads: IndexSet<String> = IndexSet::new();
    for h in hand.values() {
        extra_loads.extend(modulebazel_mod::load_repos(&h.text));
    }
    let entry = args.entry.clone();
    if let Some(entry) = &entry {
        // The other hand-written files of the overlay (a tests/ package, a .bzl BUILD.bazel
        // loads) load modules too: gawk's test package needs rules_shell.
        extra_loads.extend(modulebazel_mod::source_tree_loads(&entry.overlay()));
    }
    // The registry modules the hand-written files' labels name (`"@openssl//:crypto"`):
    // bazel_deps at the checkout's newest version; a repository the registry does not hold is
    // reported.
    let mut extra_modules: IndexMap<String, String> = IndexMap::new();
    if let Some(entry) = &entry
        && let Some(registry) = &entry.registry
        && !hand.is_empty()
    {
        let mut referenced: IndexSet<String> = IndexSet::new();
        for h in hand.values() {
            referenced.extend(project_mod::label_repos(&h.text));
        }
        let known = modulebazel_mod::modules();
        referenced.retain(|name| !known.contains_key(name) && *name != entry.name); // the known modules have their own path
        let mut sorted: Vec<String> = referenced.iter().cloned().collect();
        sorted.sort();
        extra_modules = bcr::newest_versions(registry, &sorted, None, &[])?;
        for missing in sorted.iter().filter(|name| !extra_modules.contains_key(*name)) {
            eprintln!(
                "warning: a hand-written BUILD file names @{missing}, which the registry checkout has no module for"
            );
        }
    }
    let root_hand = hand.get("").cloned().unwrap_or_default();
    // A MODULE.bazel already at the destination: its module() entry is kept (bazel_compatibility,
    // compatibility_level), the rest is regenerated and anything else it held is reported.
    let (module_attrs, module_others) = modulebazel_mod::existing_module(&destination_module(args, out));
    let (module_attrs, floor_note) = modulebazel_mod::with_bazel_floor(&module_attrs, rules_bazel_floor()?.as_deref())?;
    let src = source(args)?;
    let source_root = source_root(args)?;
    let root_package_name = root_package(args, out);
    let command = reproduce_command(args);
    let tree_warnings = tree.warnings.clone();
    let mut result = project_mod::convert_project(
        tree,
        expansion,
        &src,
        index,
        &rules_version()?,
        Some(&mut decisions),
        ports,
        &ProjectOptions {
            dev_override: dev_override.clone(),
            command: Some(command),
            source_root: Some(source_root),
            extra_loads,
            hand_targets: emit::rule_kinds(&root_hand.text),
            hand_packages: hand_packages(hand_root.as_deref()),
            hand_build: root_hand.text.clone(),
            module_attrs: module_attrs.clone(),
            module_name: entry.as_ref().map(|entry| entry.name.clone()),
            extra_modules,
            root_package: root_package_name,
            repo_file: args.http_archive_entry.as_deref().is_none_or(str::is_empty),
            ..Default::default()
        },
    )?;
    // Rendered into a staging directory, then placed: the destination (the scratch output, a
    // registry entry's overlay, the project tree) holds hand-written files too, and the converter
    // owns only the files that carry its mark (ownership.py).
    let staging = autotools::mkdtemp(&std::env::temp_dir(), "convert-staging-")?;
    let outcome = convert_project_staged(
        args,
        out,
        expansion,
        &tree_warnings,
        index,
        ports,
        &mut decisions,
        &decisions_path,
        &mut result,
        &staging,
        &root_hand,
        &hand,
        hand_root.as_deref(),
        &module_attrs,
        &module_others,
        floor_note.as_deref(),
        dev_override.as_deref(),
    );
    rmtree(&staging);
    outcome
}

/// The body of `_convert_project`'s `try:` block: render into `staging`, place, report.
#[allow(clippy::too_many_arguments)]
fn convert_project_staged(
    args: &mut ConvertArgs,
    out: &Path,
    expansion: &Expansion,
    tree_warnings: &[String],
    index: Option<&PortIndex>,
    ports: Option<&PortSnapshot>,
    decisions: &mut Decisions,
    decisions_path: &Path,
    result: &mut ProjectResult,
    staging: &Path,
    root_hand: &HandBuild,
    hand: &IndexMap<String, HandBuild>,
    hand_root: Option<&Path>,
    module_attrs: &IndexMap<String, String>,
    module_others: &[String],
    floor_note: Option<&str>,
    dev_override: Option<&str>,
) -> CliResult<i32> {
    vendor_ports(args, result, index, staging)?;
    if !args.annotate {
        emit::strip_annotations(&mut result.package);
    }
    let mut report_lines: Vec<String> = manual_programs_of(result, "");
    report_lines.extend(module_report(module_attrs, module_others, floor_note));
    let buildifier = find_buildifier(&args.buildifier);
    let build = staging.join("BUILD.bazel");
    let http_archive = args.http_archive_entry.as_deref().is_some_and(|v| !v.is_empty());
    if http_archive {
        // http_archive injects one file: the BUILD file is all generated.
        write_build(
            &build,
            &result.package,
            "@rules_cc_autoconf",
            false,
            buildifier.as_deref(),
        )?;
    } else {
        let replaced = omit_replaced(&mut result.package, root_hand, &mut report_lines);
        write_targets(
            staging,
            &result.package,
            buildifier.as_deref(),
            &replaced,
            &root_hand.text,
            &mut report_lines,
        )?;
    }
    write_text(&staging.join("MODULE.bazel"), &result.module_bazel)?;
    write_extra_files(staging, &result.extra_files)?;
    if !result.notes.is_empty() {
        report_lines.extend(["", "## Notes", ""].map(str::to_string));
        report_lines.extend(result.notes.iter().map(|n| format!("- {n}")));
    }
    let src = source(args)?;
    let shared_options: IndexSet<String> = result.option_names.iter().cloned().collect();
    convert_subprojects(
        args,
        staging,
        &src,
        &result.subdirs.clone(),
        index,
        decisions,
        &mut report_lines,
        dev_override,
        buildifier.as_deref(),
        hand,
        1,
        "",
        Some(&result.subdir_gates.clone()),
        None,
        &shared_options,
        ports,
    )?;
    // The packages that got an autoconf.bzl: each gets its hand-written BUILD.bazel once placed.
    let mut generated: Vec<String> = rglob(staging, bzl::BZL_NAME)
        .iter()
        .map(|path| match path.parent() {
            Some(parent) if parent == staging => String::new(),
            Some(parent) => relative_to(parent, staging).map(as_posix).unwrap_or_default(),
            None => String::new(),
        })
        .collect();
    generated.sort();
    let mut placed: Vec<PathBuf> = Vec::new();
    let mut removed: Vec<PathBuf> = Vec::new();
    if args.entry.is_none() {
        let (synced, stale) = ownership::sync(staging, out, &["MODULE.bazel"])?;
        placed = synced;
        removed = stale;
        if let Some(hand_root) = hand_root {
            placed.extend(place_hand_builds(
                hand_root,
                &generated,
                &mut report_lines,
                buildifier.as_deref(),
            )?);
        }
    }
    if http_archive {
        let (lines, placed_entry) = http_archive_entry(args, staging, result, &build)?;
        report_lines.extend(lines);
        placed.extend(placed_entry);
    }
    if args.bcr {
        let (entry_written, entry_removed) = write_bcr(
            args,
            out,
            staging,
            result,
            dev_override,
            &generated,
            &mut report_lines,
            buildifier.as_deref(),
        )?;
        placed.extend(entry_written);
        removed.extend(entry_removed);
    }
    if !removed.is_empty() {
        report_lines.extend([
            String::new(),
            "## Generated files removed".to_string(),
            String::new(),
            "Files an earlier run generated and this one does not. Hand-written files are never removed.".to_string(),
            String::new(),
        ]);
        report_lines.extend(removed.iter().map(|p| format!("- `{}`", p.display())));
    }
    let title = format!("converting {} {}", result.name, result.version)
        .trim()
        .to_string();
    let command = reproduce_command(args);
    write_report(
        out,
        expansion,
        tree_warnings,
        &report_lines,
        &placed,
        decisions,
        decisions_path,
        &title,
        Some(&command),
    )
}

/// The report sections on the MODULE.bazel found at the destination: the `module()` attributes
/// kept and the statements not carried over (`modulebazel.existing_module`), and the Bazel floor
/// raised to the rules' (`modulebazel.with_bazel_floor`).
fn module_report(
    module_attrs: &IndexMap<String, String>,
    module_others: &[String],
    floor_note: Option<&str>,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if !module_attrs.is_empty() {
        lines.extend([
            String::new(),
            "## MODULE.bazel: kept from the existing file".to_string(),
            String::new(),
            "The `module()` attributes the file at the destination had besides name and version:".to_string(),
            String::new(),
        ]);
        lines.extend(module_attrs.iter().map(|(attr, text)| format!("- `{attr} = {text}`")));
    }
    if let Some(floor_note) = floor_note.filter(|note| !note.is_empty()) {
        lines.extend([
            String::new(),
            "## MODULE.bazel: Bazel floor".to_string(),
            String::new(),
            format!("- {floor_note}"),
        ]);
    }
    if !module_others.is_empty() {
        lines.extend([
            String::new(),
            "## MODULE.bazel: statements not carried over".to_string(),
            String::new(),
            "The existing file held these besides `module()` and the `bazel_dep` lines the conversion regenerates; \
             they are not in the new file:"
                .to_string(),
            String::new(),
        ]);
        lines.extend(module_others.iter().map(|line| format!("- `{line}`")));
    }
    lines
}

/// `--bcr`: the registry entry, in the entry's registry or under `<out>/modules/`; returns the
/// files written and the stale generated files removed (`bcr.write_entry`).  The hand-written
/// BUILD files of the `generated` packages are placed once the generated ones are in the
/// overlay (the Python's `finish_overlay` callback).
#[allow(clippy::too_many_arguments)]
fn write_bcr(
    args: &ConvertArgs,
    out: &Path,
    staging: &Path,
    result: &ProjectResult,
    dev_override: Option<&str>,
    generated: &[String],
    report_lines: &mut Vec<String>,
    buildifier: Option<&str>,
) -> CliResult<(Vec<PathBuf>, Vec<PathBuf>)> {
    let name = match &args.entry {
        Some(entry) => entry.name.clone(),
        None => result.module_name(),
    };
    let version = args
        .bcr_version
        .clone()
        .filter(|v| !v.is_empty())
        .or_else(|| Some(result.version.clone()).filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "0.0.0".to_string());
    // The registry entry never points at a local checkout.
    let mut module_text = result.module_bazel.clone();
    if dev_override.is_some_and(|d| !d.is_empty()) || version != result.version {
        module_text = project_mod::module_bazel_text(result, &rules_version()?, None, Some(&version), Some(&name));
    }
    let registry = match &args.entry {
        Some(entry) => entry.registry.clone().unwrap_or_else(|| out.to_path_buf()),
        None => out.to_path_buf(),
    };
    // The homepage: --homepage, AC_INIT's URL argument, or the entry's existing metadata.json.
    let homepage = match args.homepage.clone().filter(|h| !h.is_empty()) {
        Some(homepage) => Some(homepage),
        None => match result.homepage.clone().filter(|h| !h.is_empty()) {
            Some(homepage) => Some(homepage),
            None => bcr::recorded_homepage(&registry, &name)?,
        },
    };
    let mut missing: Vec<&str> = Vec::new();
    for (flag, value) in [
        ("--source-url", args.source_url.as_deref()),
        ("--integrity", args.integrity.as_deref()),
        ("--homepage", homepage.as_deref()),
    ] {
        if value.is_none_or(str::is_empty) {
            missing.push(flag);
        }
    }
    let Some(homepage) = homepage.filter(|_| missing.is_empty()) else {
        return Err(CliError::Exit(format!(
            "a registry entry needs {} (AC_INIT's URL argument supplies the homepage when it has one)",
            missing.join(", ")
        )));
    };
    // The callback's own failure, kept aside: `write_entry` only carries its own error type.
    let mut failure: Option<CliError> = None;
    let mut finish_overlay = |overlay: &Path| -> Result<Vec<PathBuf>, bcr::Error> {
        match place_hand_builds(overlay, generated, report_lines, buildifier) {
            Ok(written) => Ok(written),
            Err(error) => {
                let message = error.to_string();
                failure = Some(error);
                Err(bcr::Error::Io {
                    path: overlay.to_path_buf(),
                    source: io::Error::other(message),
                })
            }
        }
    };
    let outcome = bcr::write_entry(
        &registry,
        &name,
        &version,
        staging,
        &module_text,
        args.source_url.as_deref().unwrap_or_default(),
        args.integrity.as_deref().unwrap_or_default(),
        args.strip_prefix.as_deref().filter(|s| !s.is_empty()),
        &homepage,
        Some(&mut finish_overlay),
    );
    match outcome {
        Ok(written) => Ok(written),
        Err(error) => Err(failure.take().unwrap_or_else(|| error.into())),
    }
}

/// `AC_CONFIG_SUBDIRS`: each sub-configure becomes a package of the same
/// module, at its directory (texlive's `libs/*`, `texk/*`), converted from its
/// own configure.ac and Makefile.am tree; its own AC_CONFIG_SUBDIRS are
/// followed in turn.  One MODULE.bazel, one decisions file, one report.
/// `gates` (`ProjectResult.subdir_gates`) is the `target_compatible_with` of
/// the packages their configure enters conditionally; a sub-sub-configure
/// inherits its parent's unless it has one of its own.
#[allow(clippy::too_many_arguments)]
fn convert_subprojects(
    args: &mut ConvertArgs,
    out: &Path,
    src: &Path,
    subdirs: &[String],
    index: Option<&PortIndex>,
    decisions: &mut Decisions,
    report_lines: &mut Vec<String>,
    dev_override: Option<&str>,
    buildifier: Option<&str>,
    hand: &IndexMap<String, HandBuild>,
    depth: usize,
    prefix: &str,
    gates: Option<&IndexMap<String, SubdirGate>>,
    inherited_gate: Option<&SubdirGate>,
    shared_options: &IndexSet<String>,
    ports: Option<&PortSnapshot>,
) -> CliResult<Vec<PathBuf>> {
    let mut written: Vec<PathBuf> = Vec::new();
    if depth > 4 {
        return Ok(written);
    }
    for subdir in subdirs {
        let gate: Option<SubdirGate> = gates.and_then(|gates| gates.get(subdir)).or(inherited_gate).cloned();
        let package_path = format!("{prefix}{subdir}");
        let sub_src = src.join(subdir);
        let (expansion, work, tooldir) = match run_expansion(args, Some(&sub_src)) {
            Ok(found) => found,
            Err(ExpansionFailure::Expand(error)) => {
                report_lines.extend([
                    String::new(),
                    format!("## {package_path}"),
                    String::new(),
                    format!("- not converted: {error}"),
                ]);
                continue;
            }
            Err(ExpansionFailure::Fatal(error)) => return Err(error),
        };
        let outcome = (|| -> CliResult<()> {
            let tree = markers::parse(&expansion.read().map_err(CliError::other)?).map_err(CliError::other)?;
            let hand_package = hand.get(&package_path).cloned().unwrap_or_default();
            let root_package_name = root_package(args, out);
            let command = reproduce_command(args);
            let mut result = project_mod::convert_project(
                tree,
                &expansion,
                &sub_src,
                index,
                &rules_version()?,
                Some(&mut *decisions),
                ports,
                &ProjectOptions {
                    dev_override: dev_override.map(str::to_string),
                    command: Some(command),
                    parent_headers: Some(format!("//:{TOP_HEADERS}")),
                    package_path: package_path.clone(),
                    hand_targets: emit::rule_kinds(&hand_package.text),
                    hand_build: hand_package.text.clone(),
                    root_package: root_package_name,
                    gate: gate.clone(),
                    shared_options: shared_options.clone(),
                    ..Default::default()
                },
            )?;
            result.package.path = package_path.clone();
            let directory = out.join(&package_path);
            mkdir_p(&directory)?;
            written.extend(vendor_ports(args, &mut result, index, out)?);
            if !args.annotate {
                emit::strip_annotations(&mut result.package);
            }
            let replaced = omit_replaced(&mut result.package, &hand_package, report_lines);
            written.push(write_targets(
                &directory,
                &result.package,
                buildifier,
                &replaced,
                &hand_package.text,
                report_lines,
            )?);
            written.extend(write_extra_files(&directory, &result.extra_files)?);
            report_lines.extend([
                String::new(),
                format!("## {package_path} ({} {})", result.name, result.version)
                    .trim_end_matches([' ', '(', ')'])
                    .to_string(),
                String::new(),
            ]);
            if result.notes.is_empty() {
                report_lines.push("- no notes".to_string());
            } else {
                report_lines.extend(result.notes.iter().map(|n| format!("- {n}")));
            }
            report_lines.extend(manual_programs_of(&result, &package_path));
            written.extend(convert_subprojects(
                args,
                out,
                &sub_src,
                &result.subdirs,
                index,
                decisions,
                report_lines,
                dev_override,
                buildifier,
                hand,
                depth + 1,
                &format!("{package_path}/"),
                Some(&result.subdir_gates),
                gate.as_ref(),
                shared_options,
                ports,
            )?);
            Ok(())
        })();
        cleanup(args, &work, &tooldir);
        outcome?;
    }
    Ok(written)
}

// -- check and expand ------------------------------------------------------------------

/// `check`: run GNU configure on the sources with the hermetic autotools and diff its config.h
/// (and the other configured headers) against the ones Bazel built (`--bazel-config-h`).
pub fn cmd_check(args: &mut CheckArgs) -> CliResult<i32> {
    let src = source(args)?;
    let out = resolve(&args.out);
    let (cc_env, resolver) = match check_mod::load_cc_env(args.cc_env.as_deref()) {
        Ok(loaded) => loaded,
        Err(error @ (CheckError::Runtime(_) | CheckError::CompilerNotFound(_))) => {
            eprintln!("error: {error}");
            return Ok(2);
        }
        Err(CheckError::Io { path, source }) if source.kind() == io::ErrorKind::NotFound => {
            eprintln!("error: {}", CheckError::Io { path, source });
            return Ok(2);
        }
        Err(error) => return Err(CliError::other(error)),
    };
    let tooldir = expand_mod::scratch_root("rccac-autotools").map_err(CliError::other)?;
    let autotools = Autotools::new(&tooldir, None)?;
    let mut bazel_headers: IndexMap<String, PathBuf> = IndexMap::new();
    for entry in &args.bazel_config_h {
        let (name, path) = match entry.rsplit_once('=') {
            Some((name, path)) => (name, path),
            None => ("", entry.as_str()),
        };
        let key = if name.is_empty() {
            file_name(Path::new(path))
        } else {
            name.to_string()
        };
        bazel_headers.insert(key, resolve(path));
    }
    let configure_args: Option<&[String]> = if args.configure_arg.is_empty() {
        None
    } else {
        Some(&args.configure_arg)
    };
    let outcome = check_mod::run_check(
        &autotools,
        &src,
        &out.join("gnu"),
        &cc_env,
        &*resolver,
        configure_args,
        Some(&bazel_headers),
        args.regenerate,
    );
    rmtree(&tooldir);
    let result = match outcome {
        Ok(result) => result,
        Err(CheckError::Runtime(message)) => {
            eprintln!("error: {message}");
            return Ok(1);
        }
        Err(error) => return Err(CliError::other(error)),
    };
    println!("GNU configure results: {}", result.work_dir.display());
    for header in &result.headers {
        println!(
            "  {}",
            relative_to(header, &result.work_dir)
                .map(as_posix)
                .unwrap_or_else(|| as_posix(header))
        );
    }
    println!("  output_variables.txt ({} variables)", result.substs.len());
    for (differing, delta) in &result.differences {
        write_text(
            &out.join(format!("{}.diff", file_name(Path::new(differing)))),
            &format!("{delta}\n"),
        )?;
        println!("\n{differing} differs from the Bazel header:\n{delta}");
    }
    if !bazel_headers.is_empty() && result.differences.is_empty() {
        println!("config headers match.");
    }
    Ok(if result.differences.is_empty() { 0 } else { 1 })
}

/// `expand`: write the instrumented expansion (expanded.sh) and its marker tree (tree.json), for
/// debugging the front end.
pub fn cmd_expand(args: &mut ExpandArgs) -> CliResult<i32> {
    let out = resolve(&args.out);
    mkdir_p(&out)?;
    let (expansion, work, tooldir) = match run_expansion(args, None) {
        Ok(found) => found,
        Err(ExpansionFailure::Expand(error)) => {
            eprintln!("error: {error}");
            return Ok(1);
        }
        Err(ExpansionFailure::Fatal(error)) => return Err(error),
    };
    let outcome = (|| -> CliResult<i32> {
        let tree = markers::parse(&expansion.read().map_err(CliError::other)?).map_err(CliError::other)?;
        std::fs::copy(&expansion.expanded, out.join("expanded.sh"))
            .map_err(|error| CliError::io(&expansion.expanded, error))?;
        let mut dump = Map::new();
        dump.insert(
            "configure_ac".to_string(),
            Value::from(expansion.configure_ac.to_string_lossy().into_owned()),
        );
        dump.insert(
            "m4_files".to_string(),
            Value::Array(expansion.m4_files.iter().map(|f| Value::from(f.as_str())).collect()),
        );
        dump.insert(
            "warnings".to_string(),
            Value::Array(
                expansion
                    .warnings
                    .iter()
                    .chain(tree.warnings.iter())
                    .map(|w| Value::from(w.as_str()))
                    .collect(),
            ),
        );
        dump.insert(
            "items".to_string(),
            Value::Array(tree.items.iter().map(|item| node_to_dict(&tree, item)).collect()),
        );
        let mut text = String::new();
        json_dumps(&Value::Object(dump), 2, 0, &mut text);
        write_text(&out.join("tree.json"), &text)?;
        let defuns = tree.defuns(false);
        println!(
            "expanded {}: {} m4 files, {} macro bodies, {} nodes",
            file_name(&expansion.configure_ac),
            expansion.m4_files.len(),
            defuns.len(),
            tree.walk().len()
        );
        for node in defuns {
            println!(
                "  {}  ({})  calls={}",
                tree[node].name,
                tree[node].loc.as_deref().unwrap_or("None"),
                node.calls(&tree, None).len()
            );
        }
        for warning in expansion.warnings.iter().chain(tree.warnings.iter()) {
            println!("warning: {warning}");
        }
        Ok(0)
    })();
    cleanup(args, &work, &tooldir);
    outcome
}

// -- main ---------------------------------------------------------------------------

/// Run the command line (`argv` without the program name). The exit code is 0, 1 when the
/// expansion fails, 2 on a usage or environment error or a decisions file the converter
/// rejects (an entry still `UNDECIDED`, a value of the wrong shape), 3 when decisions are
/// required.
pub fn main(argv: &[String]) -> i32 {
    let cli = match Cli::try_parse_from(std::iter::once("convert".to_string()).chain(argv.iter().cloned())) {
        Ok(cli) => cli,
        Err(error) => {
            // NOTE(port): clap's usage and help text, not argparse's; the exit status matches
            // (0 for --help, 2 for a bad command line).
            let _ = error.print();
            return error.exit_code();
        }
    };
    if cli.profile.is_some() {
        // NOTE(port): the Python wrote a cProfile; the port has none and runs the command as is.
        eprintln!("note: --profile is accepted but does nothing in the Rust port");
    }
    let outcome = match cli.command {
        Command::Convert(mut args) => cmd_convert(&mut args),
        Command::Check(mut args) => cmd_check(&mut args),
        Command::Expand(mut args) => cmd_expand(&mut args),
    };
    // `atexit`: the scratch directories `source.extract` made.
    source_mod::remove_scratch_directories();
    match outcome {
        Ok(code) => code,
        Err(CliError::Exit(message)) => {
            eprintln!("{message}");
            1
        }
        Err(CliError::Decision(error)) => {
            eprintln!("error: {error}");
            2
        }
        Err(CliError::Other(message)) => {
            // NOTE(port): the Python printed a traceback ending in this message.
            eprintln!("{message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// `cli.build_parser().parse_args(["convert", *argv])`.
    fn parse(argv: &[&str]) -> ConvertArgs {
        let cli = Cli::try_parse_from(["convert", "convert"].into_iter().chain(argv.iter().copied()))
            .expect("the command line parses");
        match cli.command {
            Command::Convert(args) => *args,
            other => panic!("not convert: {other:?}"),
        }
    }

    // The reproduce command.

    #[test]
    fn test_output_pins_keep_another_upstream_release() {
        let pair = |module: &str, version: &str| (module.to_string(), version.to_string());
        let pinned: IndexMap<String, String> = IndexMap::from([
            pair("openssl", "3.5.5.bcr.12"),
            pair("zlib", "1.3.2.bcr.1"),
            pair("rules_cc", "0.2.0"),
        ]);
        let held = [
            pair("openssl", "4.0.1.bcr.7"),
            pair("zlib", "1.3.2.bcr.3"),
            pair("libxml2", "2.15.1"),
        ];
        assert_eq!(
            output_pins(&pinned, &held),
            IndexMap::from([pair("openssl", "3.5.5.bcr.12")])
        );
    }

    #[test]
    fn test_flags_as_given() {
        // Every flag that differs from its default, in the help's order; defaults and the flags
        // that do not shape the output are left out.
        let args = parse(&[
            "--src",
            "https://x/foo-1.2.tar.gz",
            "--out",
            "out",
            "--external",
            "--dev",
            "--annotate",
            "--m4-dir",
            "m4",
            "--keep-work",
            "--buildifier",
            "/usr/bin/buildifier",
            "--decisions",
            "d.bzl",
            "--layout",
            "package",
        ]);
        assert_eq!(
            reproduce_command(&args),
            "bazel run //tools/convert -- convert --src https://x/foo-1.2.tar.gz --m4-dir m4 --out out --layout \
             package --external --annotate --decisions d.bzl --dev"
        );
        assert_eq!(
            reproduce_command(&parse(&["--src", "s", "--out", "o", "--in-repo"])),
            "bazel run //tools/convert -- convert --src s --out o --in-repo"
        );
    }

    #[test]
    fn test_entry_supplies_its_own() {
        let args = parse(&[
            "--bcr-entry",
            "bcr/modules/foo/1.2",
            "--src",
            "https://x/foo.tar.gz",
            "--integrity",
            "sha256-abc",
            "--external",
            "--dev",
            "--out",
            "/tmp/scratch",
        ]);
        assert_eq!(
            reproduce_command(&args),
            "bazel run //tools/convert -- convert --bcr-entry bcr/modules/foo/1.2 --external --dev"
        );
    }

    #[test]
    fn test_paths_relative_to_the_invocation_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = resolve_path(tmp.path());
        std::fs::create_dir(root.join("src")).unwrap();
        INVOCATION_DIR.with(|dir| *dir.borrow_mut() = Some(root.clone()));
        let home = std::env::home_dir().unwrap();
        let args = parse(&[
            "--src",
            &root.join("src").to_string_lossy(),
            "--out",
            &root.join("out").to_string_lossy(),
            "--decisions",
            &root.join("out/decisions.bzl").to_string_lossy(),
            "--m4-dir",
            &home.join("work/m4").to_string_lossy(),
        ]);
        let command = reproduce_command(&args);
        INVOCATION_DIR.with(|dir| *dir.borrow_mut() = None);
        assert_eq!(
            command,
            "bazel run //tools/convert -- convert --src src --m4-dir ~/work/m4 --out out --decisions \
             out/decisions.bzl"
        );
    }

    // The hand-written BUILD files of the generated packages.

    const OURS: &str = "# @generated by rules_cc_autoconf convert\n";

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn test_hand_builds_and_packages() {
        // Before a conversion: the root's hand-written BUILD.bazel and those of the packages an
        // earlier run generated into are read (a generated BUILD.bazel of the layout before
        // autoconf.bzl is not hand-written; its BUILD.additions.bazel is); a hand-written package
        // elsewhere is a package boundary, not a text to read.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            &root.join("BUILD.bazel"),
            "load(\":autoconf.bzl\", \"configure\")\n\nconfigure()\n",
        );
        write(&root.join("autoconf.bzl"), OURS);
        std::fs::create_dir(root.join("extension")).unwrap();
        write(&root.join("extension/BUILD.bazel"), &format!("{OURS}old = 1\n"));
        write(
            &root.join("extension/BUILD.additions.bazel"),
            "cc_library(name = \"ext\")\n",
        );
        std::fs::create_dir(root.join("tests")).unwrap();
        write(&root.join("tests/BUILD.bazel"), "cc_test(name = \"t\")\n");
        let hand = hand_builds(Some(root)).unwrap();
        let mut keys: Vec<&String> = hand.keys().collect();
        keys.sort();
        assert_eq!(keys, ["", "extension"]);
        assert_eq!(
            hand[""],
            HandBuild::new("load(\":autoconf.bzl\", \"configure\")\n\nconfigure()\n", "BUILD.bazel")
        );
        assert_eq!(
            hand["extension"],
            HandBuild::new("cc_library(name = \"ext\")\n", "BUILD.additions.bazel")
        );
        let packages: BTreeSet<String> = hand_packages(Some(root)).into_iter().collect();
        assert_eq!(packages, BTreeSet::from(["extension".to_string(), "tests".to_string()]));
        assert!(hand_builds(None).unwrap().is_empty() && hand_packages(None).is_empty());
    }

    #[test]
    fn test_place_hand_builds() {
        // After the generated files are placed: a package without a BUILD.bazel gets the stub; one
        // with a BUILD.additions.bazel of the earlier layout gets it moved in (a generated BUILD.bazel
        // in the way goes), with the top-level constants it reads loaded and the inner ones reported;
        // a BUILD.bazel that does not call the macro is reported.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let bzl_text = "\"\"\"x\"\"\"\n\nload(\"@rules_cc//cc:cc_library.bzl\", \"cc_library\")\n\nvisibility(\"private\")\n\n\
                        NO_WARNINGS = [\"-w\"]\n\ndef configure():\n\
                        \x20   SRC_HDRS = native.glob([\"*.h\"])\n    native.filegroup(name = \"h\", srcs = SRC_HDRS)\n";
        for package in ["", "extension", "other"] {
            std::fs::create_dir_all(root.join(package)).unwrap();
            write(&root.join(package).join("autoconf.bzl"), bzl_text);
        }
        write(&root.join("extension/BUILD.bazel"), &format!("{OURS}old = 1\n"));
        write(
            &root.join("extension/BUILD.additions.bazel"),
            "cc_library(\n    name = \"ext\",\n    srcs = SRC_HDRS,\n    copts = NO_WARNINGS,\n)\n",
        );
        write(&root.join("other/BUILD.bazel"), "cc_library(name = \"mine\")\n");
        let mut report: Vec<String> = Vec::new();
        let packages = ["", "extension", "other"].map(str::to_string);
        let written = place_hand_builds(root, &packages, &mut report, None).unwrap();
        let relative: Vec<String> = written
            .iter()
            .map(|p| as_posix(p.strip_prefix(root).unwrap()))
            .collect();
        assert_eq!(relative, ["BUILD.bazel", "extension/BUILD.bazel"]);
        assert_eq!(
            std::fs::read_to_string(root.join("BUILD.bazel")).unwrap(),
            bzl::build_file("", &[], &[])
        );
        let moved = std::fs::read_to_string(root.join("extension/BUILD.bazel")).unwrap();
        assert!(moved.starts_with(
            "load(\":autoconf.bzl\", \"NO_WARNINGS\", \"configure\")\nload(\"@rules_cc//cc:cc_library.bzl\", \
             \"cc_library\")\n"
        ));
        assert!(!moved.contains("old = 1"));
        assert!(moved.contains("cc_library(\n    name = \"ext\","));
        assert!(!root.join("extension/BUILD.additions.bazel").exists());
        let text = report.join("\n");
        assert!(text.contains("## Hand-written files moved"));
        assert!(text.contains("`extension/BUILD.additions.bazel` into `extension/BUILD.bazel`; it reads SRC_HDRS"));
        assert!(text.contains("## BUILD files that do not call configure()"));
        assert!(text.contains("- `other/BUILD.bazel`"));
        let packages = ["", "extension"].map(str::to_string);
        assert!(
            place_hand_builds(root, &packages, &mut Vec::new(), None)
                .unwrap()
                .is_empty()
        );
    }
}
