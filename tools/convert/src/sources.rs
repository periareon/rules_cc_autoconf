//! Sources, flags and generated files of a library or program: conditional sources, the flag
//! variables as defines / includes / copts, recipes that write headers.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::common::{
    CONFIG_HEADERS, NO_WARNINGS, SOURCE_SUFFIXES, TOP_HEADERS, dict_of_lists, header_patterns, headers_glob,
    list_literal, source_label,
};
use crate::dataflow as df;
use crate::dataflow::Cond;
use crate::decisions as dec;
use crate::decisions::{Decision, DecisionError, Decisions};
use crate::gnulibmk;
use crate::gnulibmk::{Makefile, Source};
use crate::ir::{Assign, AttrValue, Call, CheckItem, Package, Raw, Rule, Statement, Target, strings};
use crate::lower;
use crate::makefiles::{
    am_block, arm_condition_key, expand_make_text, expand_make_vars, make_var_name, option_switch, shell_unquote,
};
use crate::modulebazel;
use crate::translate::{ProjectState, condition_names, describe_in, iso_standard, slug};

/// The select() arms of an attribute: arm label -> the words that apply there.
pub type Arms = IndexMap<String, Vec<String>>;

/// What `preprocessor_flags` returns: defines, copts, standards, includes, then the copt,
/// define and include arms.
pub type PreprocessorFlags = (Vec<String>, Vec<String>, Vec<String>, Vec<String>, Arms, Arms, Arms);

/// What `conditional_sources` returns: the sources included outright, the select() arms (arm
/// label -> paths), the probe-conditioned sources (path -> expression) and the probe-conditioned
/// sources of each platform arm (arm label -> path -> expression).
pub type ConditionalSources = (
    Vec<Source>,
    Arms,
    IndexMap<String, String>,
    IndexMap<String, IndexMap<String, String>>,
);

/// A tool that generates C from a source: the BCR `bison` and `flex` modules' rules (they run
/// the module's own binary with m4 configured), and the options variable automake reads for them.
struct Generator {
    /// The suffixes of the sources the tool reads.
    suffixes: &'static [&'static str],
    /// The rule's kind, which is the module's name.
    kind: &'static str,
    /// Where the rule is loaded from.
    load_from: &'static str,
    /// The options variable automake reads for the tool (`YFLAGS`, `LFLAGS`).
    flags_var: &'static str,
}

/// Sources a tool generates C from, in the order the Python dict lists them.
const GENERATORS: [Generator; 2] = [
    Generator {
        suffixes: &gnulibmk::YACC_SUFFIXES,
        kind: "bison",
        load_from: "@bison//:bison.bzl",
        flags_var: "YFLAGS",
    },
    Generator {
        suffixes: &gnulibmk::LEX_SUFFIXES,
        kind: "flex",
        load_from: "@flex//:flex.bzl",
        flags_var: "LFLAGS",
    },
];

/// The yacc / lex suffixes whose generated output is C++.
const CXX_GENERATED: [&str; 8] = [".yy", ".y++", ".yxx", ".ypp", ".ll", ".l++", ".lxx", ".lpp"];

/// What a target compiles: C / C++ sources and the yacc / lex inputs a generator turns into them.
pub static COMPILED_SUFFIXES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut out: Vec<&'static str> = SOURCE_SUFFIXES.to_vec();
    out.extend(gnulibmk::YACC_SUFFIXES);
    out.extend(gnulibmk::LEX_SUFFIXES);
    out
});

/// `str.endswith(tuple)`: whether `path` ends with one of `suffixes`.
fn ends_with_any(path: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|suffix| path.ends_with(suffix))
}

/// `posixpath.normpath`: `.` and `..` segments and repeated slashes collapsed lexically.
fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial_slashes == 0 && comps.is_empty()) || comps.last() == Some(&"..") {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = format!("{}{}", "/".repeat(initial_slashes), comps.join("/"));
    if joined.is_empty() { ".".to_string() } else { joined }
}

/// `posixpath.join(a, b)` for two components.
fn join_path(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `posixpath.dirname`.
fn dirname(path: &str) -> String {
    match path.rfind('/') {
        None => String::new(),
        Some(at) => {
            let head = &path[..=at];
            if !head.is_empty() && head.chars().any(|c| c != '/') {
                head.trim_end_matches('/').to_string()
            } else {
                head.to_string()
            }
        }
    }
}

/// `Path.read_text(encoding="utf-8", errors="replace")`: the file's text with undecodable bytes
/// replaced and universal newlines applied.  Empty when the file cannot be read.
fn read_text(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// `attrs[key] = value` on a rule.
fn attr(rule: &mut Rule, key: &str, value: impl Into<AttrValue>) {
    rule.attrs.insert(key.to_string(), value.into());
}

/// Whether a `package.after` statement is a rule named `name`.
fn has_rule(package: &Package, name: &str) -> bool {
    package
        .after
        .iter()
        .any(|statement| matches!(statement, Statement::Rule(rule) if rule.name == name))
}

/// `bison()` / `flex()` rules (the BCR modules' own) for the yacc and lex
/// sources of one target: the generated files to compile and the `includes`
/// directories that find the generated header.
///
/// Release tarballs ship the generated `foo.c` next to `foo.y`, so the rule
/// is named `bison/foo` and writes `bison/foo.c` and `bison/foo.h` where no
/// source file is in the way; `bison` among the target's `includes` makes
/// `#include "foo.h"` find the generated header.
#[allow(clippy::too_many_arguments)]
pub fn generated_sources(
    package: &mut Package,
    mk: &Makefile,
    canonical: &str,
    sources: &[Source],
    prefix: &str,
    src: Option<&Path>,
    state: Option<&mut ProjectState>,
    mut notes: Option<&mut Vec<String>>,
) -> (Vec<String>, Vec<String>) {
    let mkname = mk.name();
    let state: Option<&ProjectState> = state.map(|s| &*s);
    let mut srcs: Vec<String> = Vec::new();
    let mut includes: Vec<String> = Vec::new();
    for source in sources {
        let Some(tool) = GENERATORS.iter().find(|g| ends_with_any(&source.path, g.suffixes)) else {
            continue;
        };
        let (kind, load_from, flags_var) = (tool.kind, tool.load_from, tool.flags_var);
        let stem = match source.path.rsplit_once('.') {
            Some((stem, _)) => stem.to_string(),
            None => source.path.clone(),
        };
        let name = format!("{prefix}{kind}/{stem}");
        let cxx = ends_with_any(&source.path, &CXX_GENERATED);
        let shipped = format!("{stem}.{}", if cxx { "cc" } else { "c" });
        if let (Some(state), Some(src)) = (state, src)
            && modulebazel::module(kind).is_some_and(|module| module.name == state.tarname)
            && src.join(prefix).join(&shipped).is_file()
        {
            // flex's scan.l, bison's parse-gram.y: the tool cannot generate
            // itself; the release ships the output, as the bootstrap does.
            if let Some(notes) = notes.as_deref_mut() {
                notes.push(format!(
                    "{prefix}{mkname}: {}: this module is {kind} itself; the shipped {shipped} is compiled \
                     instead of running the tool",
                    source.path
                ));
            }
            srcs.push(format!("{prefix}{shipped}"));
            continue;
        }
        let out_src = format!("{name}.{}", if cxx { "cc" } else { "c" });
        let out_hdr: Option<String> = if kind == "flex" && cxx {
            None
        } else {
            Some(format!("{name}.{}", if cxx { "hh" } else { "h" }))
        };
        if !has_rule(package, &name) {
            let mut words: Vec<String> = Vec::new();
            words.extend(
                mk.variables
                    .get(&format!("AM_{flags_var}"))
                    .cloned()
                    .unwrap_or_default(),
            );
            words.extend(
                mk.variables
                    .get(&format!("{canonical}_{flags_var}"))
                    .cloned()
                    .unwrap_or_default(),
            );
            words.extend(mk.generator_flags.get(&source.path).cloned().unwrap_or_default());
            // The header is always generated, under the rule's name; yacc
            // compatibility only renames outputs.
            let options: Vec<String> = words
                .into_iter()
                .filter(|o| !matches!(o.as_str(), "-d" | "--defines" | "--header" | "-y" | "--yacc"))
                .collect();
            let mut generator_input = source_label(prefix, &source.path);
            if let Some(template) = mk.subst_templates.get(&source.path) {
                // config.status writes the grammar from its template (libpcap's
                // grammar.y.in with @REENTRANT_PARSER@): an autoconf_hdr in subst mode.
                let extension = source.path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
                let template_target = format!("{prefix}{stem}_{extension}").replace('/', "_");
                if !has_rule(package, &template_target) {
                    let mut rule = Rule::new("autoconf_hdr", &template_target);
                    attr(&mut rule, "out", generator_input.as_str());
                    attr(&mut rule, "mode", "subst");
                    attr(&mut rule, "template", format!("{prefix}{template}"));
                    attr(&mut rule, "deps", vec![":autoconf"]);
                    rule.comments.push(format!(
                        "{prefix}Makefile.in: {} as config.status writes it from {template}.",
                        source.path
                    ));
                    rule.load_from = Some("//autoconf:autoconf_hdr.bzl".to_string());
                    package.after.push(Statement::Rule(rule));
                }
                generator_input = format!(":{template_target}");
            }
            let mut args = vec!["-o".to_string(), format!("$(execpath {out_src})")];
            if let Some(hdr) = &out_hdr {
                if kind == "bison" {
                    args.push(format!("--defines=$(execpath {hdr})"));
                } else {
                    args.push(format!("--header-file=$(execpath {hdr})"));
                }
            }
            if kind == "flex" && cxx {
                args.push("--c++".to_string());
            }
            // Quiet, as the C compiles are: a consumer cannot act on the grammar's warnings.
            args.push(if kind == "bison" { "-Wnone" } else { "--nowarn" }.to_string());
            args.extend(options);
            args.push(format!("$(execpath {generator_input})"));
            let mut outs = vec![out_src.clone()];
            outs.extend(out_hdr.iter().cloned());
            let mut rule = Rule::new(kind, &name);
            attr(&mut rule, "srcs", vec![generator_input.clone()]);
            attr(&mut rule, "outs", outs);
            attr(&mut rule, "args", args);
            rule.comments.push(format!(
                "{prefix}{mkname}: {}, run through {kind} at build time.",
                source.path
            ));
            rule.load_from = Some(load_from.to_string());
            package.after.push(Statement::Rule(rule));
        }
        srcs.push(out_src);
        if let Some(hdr) = &out_hdr {
            srcs.push(hdr.clone());
        }
        // `includes` rather than `-I$(BINDIR)/...` copts: Bazel resolves the directory under the
        // owning repository for both source and generated trees (an external repository's
        // generated files live under bazel-out/.../external/<repo>, where $(BINDIR)/<pkg> is wrong).
        let include = format!("{prefix}{kind}");
        let nested = match stem.rsplit_once('/') {
            Some((directory, _)) => format!("{include}/{directory}"),
            None => include.clone(),
        };
        for directory in [include, nested] {
            if !includes.contains(&directory) {
                includes.push(directory);
            }
        }
    }
    (srcs, includes)
}

/// `.c` files, and the `.def` / `.inc` tables X-macro headers read (bison's timevar.def).
static TEXTUAL_INCLUDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^\s*#\s*include\s+[<"]([^">]+\.(?:c|def|inc))[">]"#).expect("a valid pattern"));

/// `.c` files the sources `#include` (gnulib's regex.c pulls in regcomp.c):
/// not compiled on their own, but inputs of the compiles that read them.
pub fn textual_includes(src: &Path, directory: &str, sources: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut queue: VecDeque<String> = sources
        .iter()
        .map(|s| {
            if directory.is_empty() {
                s.clone()
            } else {
                format!("{directory}/{s}")
            }
        })
        .collect();
    let compiled: IndexSet<String> = queue.iter().cloned().collect();
    let mut seen: IndexSet<String> = compiled.clone();
    while let Some(path) = queue.pop_front() {
        let file = src.join(&path);
        if !file.is_file() {
            continue;
        }
        let text = read_text(&file);
        for captures in TEXTUAL_INCLUDE_RE.captures_iter(&text) {
            let name = &captures[1];
            // Next to the including file, else from the tree's root (bison's
            // src/scan-skel-c.c includes "src/scan-skel.c" through -I$(top_srcdir)).
            let mut included = normpath(&join_path(&dirname(&path), name));
            if included.starts_with("..") || !src.join(&included).is_file() {
                included = normpath(name);
            }
            if included.starts_with("..") || !src.join(&included).is_file() {
                continue;
            }
            if seen.contains(&included) {
                // A source compiled on its own that another source also includes
                // (mpfr's pow_uj.c reads pow_ui.c): a textual header as well.
                if compiled.contains(&included) && !found.contains(&included) {
                    found.push(included);
                }
                continue;
            }
            seen.insert(included.clone());
            found.push(included.clone());
            queue.push_back(included);
        }
    }
    found.sort();
    found
}

/// `../x.h` includes: files a source reads from a parent directory.
static PARENT_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^\s*#\s*include\s+"(\.\./[^"]+\.h)""#).expect("a valid pattern"));

/// `sub.rglob("*.c")`: the `.c` files under `dir` (relative to the tree as `rel`), symlinked
/// directories not entered; each as (its directory relative to the tree, its path).
fn c_files(dir: &Path, rel: &str, out: &mut Vec<(String, std::path::PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            c_files(&path, &join_path(rel, &name), out);
        } else if name.ends_with(".c") && path.is_file() {
            out.push((rel.to_string(), path));
        }
    }
}

/// Files under `src` that sources in a subdirectory with a configure.ac of its own include through
/// `../` (relative paths out of their package): textual headers of the root config headers library.
pub fn cross_package_includes(src: &Path, root: &Path) -> Vec<String> {
    if src != root {
        return Vec::new();
    }
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut subs: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(src) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("configure.ac").exists() {
                subs.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    subs.sort();
    for sub in subs {
        let mut files: Vec<(String, std::path::PathBuf)> = Vec::new();
        c_files(&src.join(&sub), &sub, &mut files);
        for (source_dir, source) in files {
            let text = read_text(&source);
            let names = TEXTUAL_INCLUDE_RE
                .captures_iter(&text)
                .map(|c| c[1].to_string())
                .chain(PARENT_HEADER_RE.captures_iter(&text).map(|c| c[1].to_string()));
            for name in names {
                if !name.starts_with("../") {
                    continue;
                }
                let target = normpath(&join_path(&source_dir, &name));
                if !target.starts_with("..") && src.join(&target).is_file() && !target.starts_with(&format!("{sub}/")) {
                    out.insert(target);
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Top-level sources read by other compiles ride along with the config headers.
pub fn root_textual(package: &mut Package, files: &[String], notes: &mut Vec<String>) {
    let position = package
        .after
        .iter()
        .position(|s| matches!(s, Statement::Rule(rule) if rule.name == TOP_HEADERS))
        .or_else(|| {
            package
                .after
                .iter()
                .position(|s| matches!(s, Statement::Rule(rule) if rule.name == CONFIG_HEADERS))
        });
    let Some(position) = position else {
        notes.push(format!(
            "{}: included by other sources but no {CONFIG_HEADERS} library to carry them",
            files.join(", ")
        ));
        return;
    };
    let Statement::Rule(rule) = &mut package.after[position] else {
        return;
    };
    let mut merged: BTreeSet<String> = strings(rule.attrs.get("textual_hdrs"))
        .unwrap_or_else(|e| panic!("{e}"))
        .into_iter()
        .collect();
    merged.extend(files.iter().cloned());
    attr(rule, "textual_hdrs", merged.into_iter().collect::<Vec<String>>());
}

/// The flag variables read for a target, `{}` standing for its canonical name.
const FLAG_VARIABLES: [&str; 5] = ["DEFS", "AM_CPPFLAGS", "{}_CPPFLAGS", "AM_CFLAGS", "{}_CFLAGS"];

/// `-f` options that are the build's choice, not the sources' requirement.
const OPTIMIZATION_FLAGS: [&str; 10] = [
    "-fomit-frame-pointer",
    "-fno-omit-frame-pointer",
    "-fPIC",
    "-fpic",
    "-fPIE",
    "-fpie",
    "-fstack-protector",
    "-fstack-protector-strong",
    "-fstack-protector-all",
    "-fno-common",
];

/// The standards the script or a Makefile forces with `-std=` (`CFLAGS="$CFLAGS -std=gnu11"`,
/// `AM_CFLAGS = -std=gnu99`): configure compiles everything in that mode, so it is pinned on
/// every target of the package (`pinned_standards`) and recorded by a checks.AC_LANG_STANDARD
/// of the main target where no macro records it (AC_PROG_CC_C99, AX_CXX_COMPILE_STDCXX).  The
/// last `-std` on a compile line wins: a Makefile's comes after CFLAGS, which comes after the
/// switch a macro appended to CC, so a flag overrides a macro's pin.
pub fn require_standards(main: &mut Target, state: &mut ProjectState, notes: &mut Vec<String>) {
    let mut wanted: IndexMap<String, Option<String>> = IndexMap::from([
        ("C".to_string(), state.c_standard.clone()),
        ("CXX".to_string(), state.cxx_standard.clone()),
    ]);
    let mut origins: IndexMap<String, String> = IndexMap::from([
        ("C".to_string(), "CFLAGS".to_string()),
        ("CXX".to_string(), "CXXFLAGS".to_string()),
    ]);
    for (lang, standard) in &state.makefile_standards {
        wanted.insert(lang.clone(), Some(standard.clone()));
        origins.insert(lang.clone(), "Makefile.am".to_string());
    }
    for lang in ["C", "CXX"] {
        let Some(chosen) = wanted.get(lang).cloned().flatten().filter(|c| !c.is_empty()) else {
            continue;
        };
        let origin = origins.get(lang).cloned().unwrap_or_default();
        if state.pinned_standards.get(lang) != Some(&chosen) {
            state.pinned_standards.insert(lang.to_string(), chosen.clone());
            state
                .standard_origins
                .insert(lang.to_string(), format!("{origin}: -std={chosen}"));
            notes.push(format!(
                "{origin} passes -std={chosen}: every target and check compiles in that mode"
            ));
        }
        let iso = iso_standard(&chosen);
        if state.required_standards.contains(&iso) {
            continue;
        }
        state.required_standards.insert(iso);
        let mut call = Call::new("checks.AC_LANG_STANDARD").arg(chosen.as_str());
        call.comments.push(format!(
            "{origin} passes -std={chosen}: the mode every target of the package is pinned to."
        ));
        main.checks.push(CheckItem::Call(call));
    }
}

/// `-std=` options of a Makefile's flags, for `require_standards`: per language, the last one wins.
pub fn record_makefile_standards(options: &[String], state: &mut ProjectState) {
    for option in options {
        let value: String = option.chars().skip("-std=".len()).collect();
        let lang = if value.contains("++") { "CXX" } else { "C" };
        state.makefile_standards.insert(lang.to_string(), value);
    }
}

/// A make word: the text, or the text with the automake conditional it is under.
pub(crate) trait MakeWord: Clone {
    /// The word's text.
    fn text(&self) -> &str;
    /// The automake conditional the word is under; None for a bare word.
    fn condition(&self) -> Option<&str>;
    /// The same word with another text.
    fn with_text(&self, text: String) -> Self;
}

impl MakeWord for String {
    fn text(&self) -> &str {
        self
    }

    fn condition(&self) -> Option<&str> {
        None
    }

    fn with_text(&self, text: String) -> Self {
        text
    }
}

impl MakeWord for (String, String) {
    fn text(&self) -> &str {
        &self.0
    }

    fn condition(&self) -> Option<&str> {
        Some(&self.1)
    }

    fn with_text(&self, text: String) -> Self {
        (text, self.1.clone())
    }
}

/// `-I $(top_srcdir)/src/w32/include` (make): the option and its separate argument as one
/// word; for (word, condition) pairs, the pair's condition is the option's.
pub(crate) fn joined_options<W: MakeWord>(words: &[W]) -> Vec<W> {
    let mut out: Vec<W> = Vec::new();
    let mut skip = false;
    for (index, word) in words.iter().enumerate() {
        if skip {
            skip = false;
            continue;
        }
        let text = word.text();
        if (text == "-I" || text == "-D")
            && let Some(following) = words.get(index + 1)
            && (word.condition().is_none() || following.condition() == word.condition())
        {
            out.push(word.with_text(format!("{text}{}", following.text())));
            skip = true;
            continue;
        }
        out.push(word.clone());
    }
    out
}

/// `${VAR}` spelled as `$(VAR)`.
static BRACE_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("a valid pattern"));
/// A machine option (`-mavx2`, `-march=armv8-a+crypto`).
static MACHINE_OPTION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-m[a-z0-9][a-z0-9+=.-]*\z").expect("a valid pattern"));
/// A code generation option (`-fno-builtin`, `-fvisibility=hidden`).
static CODEGEN_OPTION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-f[a-z][a-z0-9-]*(?:=[A-Za-z0-9_.-]+)?\z").expect("a valid pattern"));

/// `str(decision.value)`: a cppflag decision's string.
///
/// NOTE(port): Python's `str(None)` is `"None"`; a normalized cppflag decision always carries a
/// string, so the arm is unreachable in practice but spelled the same.
fn scalar_text(value: Option<&dec::Scalar>) -> String {
    match value {
        Some(dec::Scalar::Str(text)) => text.clone(),
        Some(dec::Scalar::Int(number)) => number.to_string(),
        None => "None".to_string(),
    }
}

/// A `-D` option as a local_defines entry, its configure-computed value decided
/// (`cppflag:`); None when it is left out.
fn define_of(
    item: &str,
    variable: &str,
    mk: &Makefile,
    directory: &str,
    state: &ProjectState,
    decisions: &mut Decisions,
    notes: &mut Vec<String>,
) -> Result<Option<String>, DecisionError> {
    let mkname = mk.name();
    let body = item.get(2..).unwrap_or("");
    let (name, eq, value) = match body.split_once('=') {
        Some((name, value)) => (name, true, value),
        None => (body, false, ""),
    };
    let mut value = shell_unquote(&expand_make_text(value, mk, state, 0));
    // BIND's `-DVERSION=\"${VERSION}\"` with `VERSION=@BIND9_VERSION@`: a substitution configure
    // sets to one literal is that literal.
    for (var, literal) in &state.literal_substs {
        if !state.template_vars.contains_key(var) && value.contains(&format!("@{var}@")) {
            value = value.replace(&format!("@{var}@"), literal);
        }
    }
    // `-DPPPD_RUNTIME_DIR='"@PPPD_RUNTIME_DIR@"'` of a value option's variable: the make
    // variable `$(PPPD_RUNTIME_DIR)` of the main autoconf target's build setting,
    // which the owner lists in `toolchains`, so the define follows the flag as the
    // substitution does.
    let templated: Vec<String> = state
        .template_vars
        .keys()
        .filter(|var| value.contains(&format!("@{var}@")))
        .cloned()
        .collect();
    for var in &templated {
        value = value.replace(&format!("@{var}@"), &format!("$({var})"));
    }
    let mut plain = value.clone();
    for var in &templated {
        plain = plain.replace(&format!("$({var})"), "");
    }
    let dir = if directory.is_empty() { "." } else { directory };
    if plain.contains('$') || plain.contains('@') || name.contains('$') {
        // `-DSHLIBEXT=$(SHLIBEXT)`: a value only configure computes.
        let mut request = dec::Request::new(
            format!("cppflag:{dir}:{name}"),
            "cppflag",
            format!("{dir}/{mkname}"),
            format!("{item} ({variable}) has a value only configure computes"),
        );
        request.context.insert(
            "expanded".to_string(),
            dec::ContextValue::Str(format!("-D{name}={value}")),
        );
        let decision = decisions.resolve(&request)?;
        match decision {
            Some(decision) if !decision.ignore() => value = scalar_text(decision.value.as_ref()),
            _ => {
                notes.push(format!(
                    "{dir}/{mkname}: {variable} {item} left out (cppflag decision missing or IGNORE)"
                ));
                return Ok(None);
            }
        }
    }
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        // Bazel tokenizes local_defines like a shell: a C string
        // literal keeps its quotes only when they are escaped.
        value = format!("\"\\\"{}\\\"\"", &value[1..value.len() - 1]);
    }
    let define = if eq {
        format!("{name}={value}")
    } else {
        name.to_string()
    };
    Ok(if !name.is_empty() && name != "HAVE_CONFIG_H" {
        Some(define)
    } else {
        None
    })
}

/// A `-I` option as a package-relative includes entry; None when it is left out.
fn include_dir(
    item: &str,
    variable: &str,
    mk: &Makefile,
    directory: &str,
    state: &ProjectState,
    notes: &mut Vec<String>,
) -> Option<String> {
    let mkname = mk.name();
    let option = BRACE_VAR_RE.replace_all(item, "$$(${1})"); // `-I${top_srcdir}` (ppp)
    let bare = option.get(2..).unwrap_or("").trim_matches(|c| c == '"' || c == '\'');
    let mut path = expand_make_text(bare, mk, state, 0);
    // A hand-written Makefile.in sets `top_srcdir = @top_srcdir@` itself (BIND): the directory
    // substitutions are the make variables of the same names.
    for name in ["top_srcdir", "srcdir", "top_builddir", "builddir"] {
        path = path.replace(&format!("@{name}@"), &format!("$({name})"));
    }
    let mut base = directory.to_string();
    let dir = if directory.is_empty() { "." } else { directory };
    for (variable_, replacement) in [
        ("$(top_srcdir)", String::new()),
        ("$(srcdir)", directory.to_string()),
        ("$(top_builddir)", "$(BINDIR)".to_string()),
        ("$(builddir)", format!("$(BINDIR)/{directory}")),
    ] {
        if let Some(rest) = path.strip_prefix(variable_) {
            path = rest.trim_start_matches('/').to_string();
            base = replacement;
            break;
        }
    }
    if path.contains("$(") || path.contains('@') {
        notes.push(format!(
            "{dir}/{mkname}: {variable} {item} needs make's expansion; left out"
        ));
        return None;
    }
    let mut joined = normpath(&if !path.is_empty() {
        join_path(&base, &path)
    } else if !base.is_empty() {
        base.clone()
    } else {
        ".".to_string()
    });
    if joined.starts_with("..") {
        notes.push(format!("{dir}/{mkname}: {variable} {item} leaves the tree; left out"));
        return None;
    }
    if let Some(rest) = joined.strip_prefix("$(BINDIR)") {
        let rest = rest.trim_start_matches('/');
        joined = if rest.is_empty() {
            ".".to_string()
        } else {
            rest.to_string()
        };
    }
    Some(joined)
}

/// `libgrubgcry_a_CPPFLAGS = $(AM_CPPFLAGS) $(CPPFLAGS_GCRY)`: the flag classes a Makefile
/// defines (grub's conf/Makefile.common) are spelled out; a variable only configure sets
/// (`$(HOST_CPPFLAGS)`) stays a reference, reported by the caller.
/// A `$(VAR)` the Makefile itself defines is expanded; one configure sets to a single
/// literal (a pkg-config package's found action, `$(FUSE_CFLAGS)` = `-DFUSE_USE_VERSION=32`)
/// is spelled out too.  Both for the unconditional words and for the words under a
/// conditional, which otherwise could never be classified.
fn spelled_out(words: &[String], mk: &Makefile, literal_substs: &IndexMap<String, String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in expand_make_vars(words, mk, 0) {
        match make_var_name(&item).and_then(|name| literal_substs.get(&name)) {
            Some(value) => out.extend(value.split_whitespace().map(str::to_string)),
            None => out.push(item),
        }
    }
    joined_options(&out)
}

/// `-D` and `-I` options of DEFS / AM_CPPFLAGS / <target>_CPPFLAGS (and the
/// CFLAGS variables) as local_defines, copts and includes. `$(VAR)` in a define's
/// value is expanded from the Makefile.am and automake's default
/// directories (`-DDEFPATH=$(DEFPATH)`); what configure alone knows
/// (`-DSHLIBEXT=$(SHLIBEXT)`) is reported and left out.
pub fn preprocessor_flags(
    mk: &Makefile,
    canonical: &str,
    directory: &str,
    notes: &mut Vec<String>,
    state: &mut ProjectState,
    decisions: &mut Decisions,
) -> Result<PreprocessorFlags, DecisionError> {
    let mkname = mk.name();
    let mut defines: Vec<String> = Vec::new();
    let mut copts: Vec<String> = Vec::new();
    let mut copt_arms: Arms = IndexMap::new(); // select() arm label -> machine options under that conditional
    let mut define_arms: Arms = IndexMap::new(); // select() arm label -> defines under that conditional
    let mut includes: Vec<String> = Vec::new(); // `-I` options, package-relative: a `-I` copt would be execroot-relative
    let mut include_arms: Arms = IndexMap::new(); // select() arm label -> `-I` directories under that conditional
    let mut standards: Vec<String> = Vec::new(); // `-std=` options: a requirement check, not a pin (see require_standards)
    let mut unknown_vars: BTreeSet<(String, String)> = BTreeSet::new(); // (flag variable, the `$(VAR)` word only configure sets)
    let dir = if directory.is_empty() { "." } else { directory };
    for variable in FLAG_VARIABLES.iter().map(|v| v.replace("{}", canonical)) {
        let variable = variable.as_str();
        let mut items = spelled_out(
            &mk.variables.get(variable).cloned().unwrap_or_default(),
            mk,
            &state.literal_substs,
        );
        // `AM_CPPFLAGS += -DENABLE_MERGE` inside `if ENABLE_MERGE`: the words
        // count when the conditional is decided ALWAYS (the same decision that
        // compiles the sources under it); under a conditional that is one select() arm,
        // the defines, includes and code-generation options go in that arm; otherwise
        // they are reported.
        let conditional: Vec<(String, String)> = mk.conditional_variables.get(variable).cloned().unwrap_or_default();
        for (word, cond) in joined_options(&conditional) {
            let decision = am_decision(&cond, decisions)?;
            // The arm label: a decided select(), or the one arm a flag-driven (or host-OS)
            // conditional lowers to on its own (`if PPP_WITH_PLUGINS` over `--enable-plugins`),
            // as `conditional_sources` resolves it for sources.  Unlike automake's
            // `resolve_conditional`, a complement arm (`!<label>`) is accepted here: `arm_dict`
            // renders it as the default arm.
            let label = match &decision {
                Some(decision) => decision.arm.clone(),
                None => conditional_arm(&cond, state),
            };
            for option in spelled_out(std::slice::from_ref(&word), mk, &state.literal_substs) {
                if decision.as_ref().is_some_and(|d| d.always()) {
                    items.push(option);
                } else if let Some(label) = &label
                    && option.starts_with("-I")
                {
                    // make's `AM_CPPFLAGS += -I $(top_srcdir)/src/w32/include` under `if WINDOWSENV`:
                    // the directory goes in that arm of includes.
                    if let Some(included) = include_dir(&option, variable, mk, directory, state, notes)
                        && !includes.contains(&included)
                    {
                        let arm = include_arms.entry(label.clone()).or_default();
                        if !arm.contains(&included) {
                            arm.push(included);
                        }
                    }
                } else if let Some(label) = &label
                    && option.starts_with("-D")
                {
                    // ppp's `pppd_CPPFLAGS += -DPPPD_PLUGIN_DIR=...` under `if PPP_WITH_PLUGINS`: the
                    // define goes in that arm of local_defines.
                    if let Some(define) = define_of(&option, variable, mk, directory, state, decisions, notes)?
                        && !defines.contains(&define)
                    {
                        let arm = define_arms.entry(label.clone()).or_default();
                        if !arm.contains(&define) {
                            arm.push(define);
                        }
                    }
                } else if let Some(label) = &label
                    && (MACHINE_OPTION_RE.is_match(&option)
                        || (CODEGEN_OPTION_RE.is_match(&option) && !OPTIMIZATION_FLAGS.contains(&option.as_str())))
                {
                    // `src_libcksum_avx2_a_CFLAGS = -mavx2` under a conditional decided as a
                    // select() arm: the machine and code-generation options go in that arm of copts
                    // (an option the unconditional flags carry already, `$(AM_CFLAGS)` expanded under
                    // the conditional too, is not repeated).
                    if !copts.contains(&option) {
                        let arm = copt_arms.entry(label.clone()).or_default();
                        if !arm.contains(&option) {
                            arm.push(option);
                        }
                    }
                } else if option.starts_with("-std=") {
                    if !standards.contains(&option) {
                        standards.push(option);
                    }
                } else if make_var_name(&option).is_some() {
                    unknown_vars.insert((variable.to_string(), option));
                } else if option.starts_with("-W")
                    || option.starts_with("-O")
                    || option.starts_with("-g")
                    || OPTIMIZATION_FLAGS.contains(&option.as_str())
                {
                    // warnings and optimization levels: the build's own business, as above
                } else if decision.as_ref().is_none_or(|d| !d.never()) {
                    notes.push(format!(
                        "{dir}/{mkname}: {variable} {option} under `if {cond}` left out (decide \
                         am_conditional:{cond} ALWAYS to keep it)"
                    ));
                }
            }
        }
        for item in joined_options(&items) {
            let option = item.as_str();
            if option.starts_with("-D") {
                if let Some(define) = define_of(option, variable, mk, directory, state, decisions, notes)?
                    && !defines.contains(&define)
                {
                    defines.push(define);
                }
            } else if option.starts_with("-std=") {
                if !standards.contains(&item) {
                    standards.push(item.clone());
                }
            } else if MACHINE_OPTION_RE.is_match(option) {
                // Machine options (`-mavx2`, `-march=armv8-a+crypto`): the SIMD variants of
                // coreutils' cksum and wc are compiled with them, under a conditional
                // that selects the CPU.
                if !copts.contains(&item) {
                    copts.push(item.clone());
                }
            } else if CODEGEN_OPTION_RE.is_match(option) && !OPTIMIZATION_FLAGS.contains(&option) {
                // Code generation options the sources rely on (grub's `-fno-builtin`,
                // `-fno-strict-aliasing`); warnings (`-W...`) and optimization levels are the
                // build's own business and are left out.
                if !copts.contains(&item) {
                    copts.push(item.clone());
                }
            } else if make_var_name(option).is_some() {
                unknown_vars.insert((variable.to_string(), item.clone()));
            } else if option.starts_with("-I")
                && let Some(joined) = include_dir(option, variable, mk, directory, state, notes)
                && !includes.contains(&joined)
            {
                includes.push(joined);
            }
        }
    }
    let unknown_options: BTreeSet<&String> = unknown_vars.iter().map(|(_, option)| option).collect();
    for option in unknown_options {
        let note = format!(
            "{dir}/{mkname}: {option} in the flag variables: a value only configure computes; its options \
             are left out (a `variable:` decision gives the substitution, not these flags)"
        );
        if !notes.contains(&note) {
            // once per Makefile, not once per target
            notes.push(note);
        }
    }
    Ok((
        defines,
        copts,
        standards,
        includes,
        copt_arms,
        define_arms,
        include_arms,
    ))
}

/// The condition of automake conditional `name` as AM_CONDITIONAL's test lowered; `!NAME`
/// (an `else` branch, `if !NAME`) is its negation, `A && B` (nested blocks) their conjunction.
pub fn am_condition(name: &str, state: &ProjectState) -> Option<Cond> {
    let mut conds: Vec<Cond> = Vec::new();
    for part in name.split(" && ") {
        let cond = state.am_conditionals.get(part.trim_start_matches('!'))?;
        conds.push(if part.starts_with('!') {
            df::neg(cond.clone())
        } else {
            cond.clone()
        });
    }
    if conds.len() > 1 {
        Some(df::conj(conds))
    } else {
        conds.into_iter().next()
    }
}

/// A bare-word decision of kind `am_conditional` for `key`.
fn am_word(key: &str, word: &str) -> Decision {
    let mut decision = Decision::new("am_conditional", key);
    decision.word = Some(word.to_string());
    decision
}

/// The `am_conditional:` decision for `name`; for `!NAME`, NAME's decision inverted (ALWAYS and
/// NEVER swap, a select() arm becomes its complement, `!<label>`); for `A && B`, the whole's
/// decision, else the parts' combined (a NEVER anywhere, ALWAYS throughout, or one part's arm).
pub fn am_decision(name: &str, decisions: &mut Decisions) -> Result<Option<Decision>, DecisionError> {
    if let Some(key) = arm_condition_key(name) {
        // Not an automake conditional: the arm of a select() discovery read a word under.
        let mut decision = Decision::new("am_conditional", format!("am_conditional:{name}"));
        decision.arm = Some(key.to_string());
        return Ok(Some(decision));
    }
    let parts: Vec<&str> = name.split(" && ").collect();
    if parts.len() == 1 {
        let decision = decisions.optional(
            &format!("am_conditional:{}", name.trim_start_matches('!')),
            "am_conditional",
        )?;
        return Ok(invert_am_decision(decision, name));
    }
    let whole = decisions.optional(&format!("am_conditional:{name}"), "am_conditional")?;
    if whole.is_some() {
        return Ok(whole);
    }
    let mut results: Vec<Option<Decision>> = Vec::new();
    for part in &parts {
        results.push(am_decision(part, decisions)?);
    }
    let key = format!("am_conditional:{name}");
    if results.iter().any(|r| r.as_ref().is_some_and(|r| r.never())) {
        return Ok(Some(am_word(&key, "NEVER")));
    }
    let settled: Vec<&Decision> = results.iter().flatten().collect();
    if settled.len() == results.len() {
        let arms: Vec<String> = settled.iter().filter_map(|r| r.arm.clone()).collect();
        if arms.is_empty() {
            return Ok(Some(am_word(&key, "ALWAYS")));
        }
        if arms.len() == 1 {
            let mut decision = Decision::new("am_conditional", key);
            decision.arm = Some(arms[0].clone());
            return Ok(Some(decision));
        }
    }
    Ok(None)
}

/// ppp's tls.c under `if PPP_WITH_EAPTLS` and, in its `else`, under `if PPP_WITH_PEAP`
/// (`!PPP_WITH_EAPTLS && PPP_WITH_PEAP`): a source that is also compiled under the negated
/// conditional itself is compiled under the union, so the negation drops out of the compound.
pub fn simplified_conditions(sources: &[Source]) -> Vec<Source> {
    let mut by_path: IndexMap<String, IndexSet<String>> = IndexMap::new();
    for source in sources {
        if let Some(condition) = &source.condition
            && !condition.is_empty()
        {
            by_path
                .entry(source.path.clone())
                .or_default()
                .insert(condition.clone());
        }
    }
    let mut out: Vec<Source> = Vec::new();
    for source in sources {
        let Some(condition) = source.condition.as_deref().filter(|c| !c.is_empty() && c.contains('!')) else {
            out.push(source.clone());
            continue;
        };
        let parts: Vec<&str> = condition.split(" && ").collect();
        let kept: Vec<&str> = parts
            .iter()
            .copied()
            .filter(|p| !(p.starts_with('!') && by_path.get(&source.path).is_some_and(|set| set.contains(&p[1..]))))
            .collect();
        if kept == parts {
            out.push(source.clone());
        } else {
            let mut replaced = source.clone();
            let joined = kept.join(" && ");
            replaced.condition = if joined.is_empty() { None } else { Some(joined) };
            out.push(replaced);
        }
    }
    out
}

/// NAME's `am_conditional:` decision read for `!NAME`: ALWAYS and NEVER swap, a select() arm
/// becomes its complement (`!<label>`); any other name's decision is returned as it is.
pub fn invert_am_decision(decision: Option<Decision>, name: &str) -> Option<Decision> {
    let mut decision = decision?;
    if !name.starts_with('!') {
        return Some(decision);
    }
    if decision.always() {
        decision.word = Some("NEVER".to_string());
    } else if decision.never() {
        decision.word = Some("ALWAYS".to_string());
    } else if let Some(arm) = &decision.arm {
        decision.arm = Some(format!("!{arm}"));
    }
    Some(decision)
}

/// The one select() arm a split condition holds in: the label whose arm is TRUE while every
/// other arm is FALSE.  The default arm is spelled by the labels it excludes (`!L1,L2`), which
/// `arm_dict` renders as `{L1: [], L2: [], default: words}`.
pub fn single_arm(split: Option<&IndexMap<String, Cond>>) -> Option<String> {
    let split = split?;
    if split.is_empty() || !split.values().all(|c| *c == Cond::TRUE || *c == Cond::FALSE) {
        return None;
    }
    let true_labels: Vec<&String> = split
        .iter()
        .filter(|(_, c)| **c == Cond::TRUE)
        .map(|(l, _)| l)
        .collect();
    if true_labels.len() != 1 {
        return None;
    }
    if true_labels[0] != lower::DEFAULT_ARM {
        return Some(true_labels[0].clone());
    }
    let mut excluded: Vec<&str> = split
        .keys()
        .map(String::as_str)
        .filter(|l| *l != lower::DEFAULT_ARM)
        .collect();
    excluded.sort_unstable();
    if excluded.is_empty() {
        None
    } else {
        Some(format!("!{}", excluded.join(",")))
    }
}

/// The one arm automake conditional `name` lowers to on its own: over a configure option
/// (`flag_arms`), or over the host OS (make's `if WINDOWSENV` is the Windows arm, its `else`
/// every other platform).
pub fn conditional_arm(name: &str, state: &mut ProjectState) -> Option<String> {
    let cond = am_condition(name, state)?;
    single_arm(am_arms(&cond, state).as_ref())
}

/// The select() arms a lowered automake conditional splits into: over the host OS when it is
/// a platform condition, else over a configure option (`flag_arms`).
pub fn am_arms(cond: &Cond, state: &mut ProjectState) -> Option<IndexMap<String, Cond>> {
    if lower::platform_atoms(cond) && df::flag_atoms(cond).is_empty() {
        return Some(lower::os_arms(cond));
    }
    lower::flag_arms(cond, state, &[])
}

/// One `select()`'s arms for words that apply under `label`: the arm (each of `L1,L2`) and an
/// empty default, or, for `!L1,L2`, those arms empty and the words in the default.
pub fn arm_dict(label: &str, words: &[String]) -> Arms {
    let mut out: Arms = IndexMap::new();
    if let Some(excluded) = label.strip_prefix('!') {
        for l in excluded.split(',') {
            out.insert(l.to_string(), Vec::new());
        }
        out.insert(lower::DEFAULT_ARM.to_string(), words.to_vec());
    } else {
        for l in label.split(',') {
            out.insert(l.to_string(), words.to_vec());
        }
        out.insert(lower::DEFAULT_ARM.to_string(), Vec::new());
    }
    out
}

/// One rendered `select()` per arm label, in label order, with the label's words put through
/// `transform` (the caller's ordering, de-duplication or escaping); joined with ` + ` after a list.
pub fn arm_selects(arms: &Arms, transform: &dyn Fn(&[String]) -> Vec<String>) -> Vec<String> {
    let mut items: Vec<(&String, &Vec<String>)> = arms.iter().collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    items
        .into_iter()
        .map(|(label, words)| format!("select({})", dict_of_lists(&arm_dict(label, &transform(words)), "    ")))
        .collect()
}

/// `sorted(set(words))`.
fn sorted_unique(words: &[String]) -> Vec<String> {
    words
        .iter()
        .cloned()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect()
}

/// The includes of a target: the list, plus one `select()` per conditional whose `-I`
/// directories apply in one arm (make's `-I src/w32/include` under `if WINDOWSENV`).
pub fn includes_value(includes: &[String], arms: &Arms) -> AttrValue {
    if arms.is_empty() {
        return AttrValue::from(includes.to_vec());
    }
    AttrValue::Raw(Raw::new(format!(
        "{} + {}",
        list_literal(includes, "    "),
        arm_selects(arms, &sorted_unique).join(" + ")
    )))
}

/// `list_literal` writes the words between quotes verbatim: a define's own quotes and
/// backslashes (`X="\"/run/pppd\""`) are escaped here as a list attribute's would be.
fn escaped(words: &[String]) -> Vec<String> {
    words
        .iter()
        .map(|w| w.replace('\\', "\\\\").replace('"', "\\\""))
        .collect()
}

/// The local_defines of a target: the list, plus one `select()` per conditional whose
/// defines apply in one arm.
pub fn defines_value(defines: &[String], arms: &Arms) -> AttrValue {
    if arms.is_empty() {
        return AttrValue::from(defines.to_vec());
    }
    AttrValue::Raw(Raw::new(format!(
        "{} + {}",
        list_literal(&escaped(defines), "    "),
        arm_selects(arms, &escaped).join(" + ")
    )))
}

/// The copts of a target: `NO_WARNINGS`, then the target's own options, then one `select()`
/// per conditional whose flags apply in one arm.
pub fn copts_value(copts: &[String], arms: &Arms) -> Raw {
    let mut parts = vec![NO_WARNINGS.to_string()];
    if !copts.is_empty() {
        parts.push(list_literal(copts, "    "));
    }
    parts.extend(arm_selects(arms, &sorted_unique));
    Raw::new(parts.join(" + "))
}

/// A `printf '...' > $@` / `echo '...' >> $@` recipe line.
static WRITE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^(?:\$\(AM_V_\w+\))?\s*(printf|echo)\s+'([^']*)'\s*(>>?)\s*(?:"?\$@"?[-a-z]*|\S+)\s*$"#)
        .expect("a valid pattern")
});
/// A recipe line that only tidies up around the writes.
static RECIPE_NOISE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\$\(AM_V_\w+\))?\s*(?:rm|chmod|mv|touch)\b").expect("a valid pattern"));

/// `echo '...'` in a configmake recipe.
static CONFIGMAKE_ECHO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"echo\s+'([^']*)'").expect("a valid pattern"));
/// A `$(VAR)` reference.
static MAKE_VAR_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\([A-Za-z_][A-Za-z0-9_]*\)").expect("a valid pattern"));
/// `printf '#define NAME %s\n' $(x_c_make)` in a configmake recipe.
static CONFIGMAKE_PRINTF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"printf\s+'#define\s+([A-Z_][A-Z0-9_]*)\s+%s\\n'\s+\$\(([a-z_]+)_c_make\)").expect("a valid pattern")
});

/// gnulib's `configmake.h`: one `#define BINDIR "..."` per installation
/// directory, each `$(x_c_make)` being the directory as a C string.  The
/// directories are automake's defaults (`--prefix=/usr/local`), as the
/// converter assumes everywhere.
pub(crate) fn configmake_content(recipe: &[String], mk: &Makefile, state: &ProjectState) -> Option<Vec<String>> {
    let mut lines: Vec<String> = Vec::new();
    for line in recipe {
        for echo in CONFIGMAKE_ECHO_RE.captures_iter(line) {
            let mut text = echo[1].to_string();
            if text.contains("$(") {
                // bison's gnulib: `echo '#define PKGDATADIR "$(pkgdatadir)"'`
                text = expand_make_text(&text, mk, state, 0);
                // A variable no Makefile defines (`$(manext)`) is empty, as make expands it.
                text = MAKE_VAR_REF_RE.replace_all(&text, "").into_owned();
                if text.contains('$') || text.contains('@') {
                    return None;
                }
            }
            lines.push(text);
        }
        for define in CONFIGMAKE_PRINTF_RE.captures_iter(line) {
            let name = &define[1];
            // `$(bindir_c_make)` is `$(bindir)` as a C string literal (gnulib.mk
            // builds it with make functions the converter does not run).
            let variable = define[2].strip_suffix("_c_make").unwrap_or(&define[2]).to_string();
            let value = expand_make_text(&format!("$({variable})"), mk, state, 0);
            if value.contains('$') || value.contains('@') {
                return None;
            }
            lines.push(format!("#define {name} \"{value}\""));
        }
    }
    if lines.iter().any(|l| l.starts_with("#define")) {
        Some(lines)
    } else {
        None
    }
}

/// `"$(PACKAGE_VERSION)"`: the substitution is the quoted C literal.
static PACKAGE_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""?\$\((PACKAGE(?:_[A-Z]+)?)\)"?"#).expect("a valid pattern"));
/// `$(VAR)` of an ALLCAPS variable: configure's substitution.
static UPPER_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\(([A-Z][A-Z0-9_]*)\)").expect("a valid pattern"));

/// The lines a `printf '...' > $@` / `echo '...' >> $@` recipe writes,
/// with configure's `$(PACKAGE_VERSION)` as the `@PACKAGE_VERSION@` an
/// `autoconf_hdr(mode = "subst")` fills in; None for any other recipe.
pub fn written_content(recipe: &[String]) -> Option<Vec<String>> {
    let mut text = String::new();
    for line in recipe {
        if RECIPE_NOISE_RE.is_match(line) {
            continue;
        }
        let captures = WRITE_RE.captures(line)?;
        let (command, body, op) = (&captures[1], captures[2].to_string(), &captures[3]);
        if op == ">" {
            text.clear();
        }
        let body = if command == "printf" {
            body.replace("%%", "%")
                .replace("\\n", "\n")
                .replace("\\t", "\t")
                .replace("\\\\", "\\")
        } else {
            format!("{body}\n")
        };
        text.push_str(&body);
    }
    if text.is_empty() {
        return None;
    }
    let text = PACKAGE_VAR_RE.replace_all(&text, "@${1}@").into_owned();
    let text = UPPER_VAR_RE.replace_all(&text, "@${1}@").into_owned();
    if text.contains("$(") || text.contains("${") {
        return None;
    }
    Some(text.split('\n').map(str::to_string).collect())
}

/// The literal values the package's autoconf targets substitute `name` with (one per select arm).
pub(crate) fn subst_values(package: &Package, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for target in &package.targets {
        let lists: Vec<&Vec<CheckItem>> = std::iter::once(&target.checks).chain(target.arm_lists()).collect();
        for items in lists {
            for item in items {
                if let CheckItem::Call(call) = item
                    && call.fn_name == "checks.AC_SUBST"
                    && call.args.len() >= 2
                    && call.args[0].as_str() == Some(name)
                    && let Some(value) = call.args[1].as_str()
                {
                    out.push(value.trim_matches('\'').to_string());
                }
            }
        }
    }
    out
}

/// `-e 's|A|B|g'` of a header recipe's sed.
static SED_SUBST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-e\s+'s\|([^|]*)\|([^|]*)\|g?'").expect("a valid pattern"));
/// `-e '/P/d'` of a header recipe's sed.
static SED_DELETE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-e\s+'/([^/]*)/d'").expect("a valid pattern"));
/// A deleted line's pattern the overlays comment out.
static SED_DELETE_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_ ]+\z").expect("a valid pattern"));

/// The `s|A|B|g` and `/P/d` expressions of a header recipe's sed as substitutions: A -> B, and
/// a line with P commented out (`// P`), which is how the overlays delete it.
pub fn sed_rewrites(recipe: &[String]) -> IndexMap<String, String> {
    let mut out: IndexMap<String, String> = IndexMap::new();
    for line in recipe {
        for captures in SED_SUBST_RE.captures_iter(line) {
            let (old, new) = (&captures[1], &captures[2]);
            if !old.contains('@') && !new.contains("$(") {
                // @X@ placeholders are the rule's own
                out.insert(old.to_string(), new.to_string());
            }
        }
        for captures in SED_DELETE_RE.captures_iter(line) {
            let pattern = &captures[1];
            if SED_DELETE_WORD_RE.is_match(pattern) {
                out.insert(pattern.to_string(), format!("// {pattern}"));
            }
        }
    }
    out
}

/// `#include <x>` / `#include "x"` at the start of a written line.
static WRITTEN_INCLUDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*#\s*include\s*[<"]([^>"]+)[>"]"#).expect("a valid pattern"));
/// `@VAR@`: a substitution standing for the whole included name.
static SUBST_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A@([A-Za-z_][A-Za-z0-9_]*)@\z").expect("a valid pattern"));

/// Sources that are not in the tree: a `printf` / `echo` recipe becomes a
/// `write_file` (through an `autoconf_hdr(mode = "subst")` when the text
/// carries configure's values); any other recipe, or none, is a `generated`
/// decision (the rule that writes the file, or IGNORE).  Returns the paths
/// of the generated files and the paths left out.
#[allow(clippy::too_many_arguments)]
pub fn generated_files(
    package: &mut Package,
    mk: &Makefile,
    prefix: &str,
    sources: &[Source],
    src: &Path,
    notes: &mut Vec<String>,
    decisions: &mut Decisions,
    owner: &str,
    mut state: Option<&mut ProjectState>,
) -> Result<(Vec<String>, Vec<String>), DecisionError> {
    let mkname = mk.name();
    let mut out: Vec<String> = Vec::new();
    let mut excluded: Vec<String> = Vec::new();
    let generator_suffixes: Vec<&str> = gnulibmk::YACC_SUFFIXES
        .iter()
        .chain(gnulibmk::LEX_SUFFIXES.iter())
        .copied()
        .collect();
    for source in sources {
        let path = source_label(prefix, &source.path);
        if src.join(&path).is_file() || ends_with_any(&path, &generator_suffixes) {
            continue; // yacc / lex inputs go through `generated_sources`
        }
        if state
            .as_deref()
            .is_some_and(|state| state.generated_headers.contains(&path))
        {
            continue; // a gnulib wrapper header: the gnulib library generates it
        }
        let name = slug(&path);
        let name_in = format!("{name}_in");
        let quoted = format!("\"{path}\"");
        if package.after.iter().any(|s| match s {
            Statement::Rule(rule) => rule.name == name || rule.name == name_in,
            Statement::Raw(raw) => raw.text.contains(&quoted),
            _ => false,
        }) {
            out.push(path);
            continue;
        }
        let mut content: Option<Vec<String>> = None;
        if let Some(recipe) = mk.recipes.get(&source.path) {
            content = match state.as_deref() {
                Some(state) if source.path.ends_with("configmake.h") => configmake_content(recipe, mk, state),
                _ => written_content(recipe),
            };
        }
        let Some(content) = content else {
            let recipe = match mk.recipes.get(&source.path) {
                Some(lines) => {
                    dec::ContextValue::List(lines.iter().map(|line| dec::ContextValue::Str(line.clone())).collect())
                }
                None => dec::ContextValue::None,
            };
            let mut request = dec::Request::new(
                format!("generated:{path}"),
                "generated",
                format!("{prefix}{mkname} ({owner})"),
                format!(
                    "{} is not in the tree and {}",
                    source.path,
                    if mk.recipes.contains_key(&source.path) {
                        "its recipe is not one the converter translates"
                    } else {
                        "no rule of the Makefile.am writes it"
                    }
                ),
            );
            request.context.insert("recipe".to_string(), recipe);
            let decision = decisions.resolve(&request)?;
            let Some(decision) = decision.filter(|d| !d.ignore()) else {
                notes.push(format!(
                    "{prefix}{mkname}: {} left out (generated decision missing or IGNORE)",
                    source.path
                ));
                excluded.push(path);
                continue;
            };
            if let Some(attrs) = &decision.attrs {
                // A library provides the file with whatever it includes (BIND's `code.h`, which
                // gen writes to include the rdata/ tree): a dep in the file's place.
                let labels: Vec<String> = attrs.values().flat_map(dec::attr_strings).map(str::to_string).collect();
                if let Some(state) = state.as_deref_mut() {
                    for label in &labels {
                        if let Some(target) = label.strip_prefix(':')
                            && !state.hand_targets.contains_key(target)
                        {
                            return Err(DecisionError::new(format!(
                                "generated:{path}: {label} is not a rule of the hand-written BUILD file"
                            )));
                        }
                    }
                    state.generated_deps.insert(path.clone(), labels.clone());
                }
                notes.push(format!(
                    "{prefix}{mkname}: {} comes from {} (generated decision)",
                    source.path,
                    labels.join(", ")
                ));
                excluded.push(path);
                continue;
            }
            if let Some(label) = &decision.label {
                // A rule of the hand-written BUILD.bazel writes it; the consumer names the file.
                if let Some(state) = state.as_deref()
                    && let Some(target) = label.strip_prefix(':')
                    && !state.hand_targets.contains_key(target)
                {
                    notes.push(format!(
                        "{prefix}{mkname}: {} is expected from {label}, which the hand-written BUILD file does \
                         not define",
                        source.path
                    ));
                }
                out.push(path);
                continue;
            }
            if let Some(rule) = &decision.rule {
                package.after.push(Statement::Raw(Raw::new(rule.clone())));
                let added: Vec<String> = decision
                    .loads
                    .iter()
                    .flatten()
                    .filter(|line| !package.loads.contains(line))
                    .cloned()
                    .collect();
                package.loads.extend(added);
            }
            out.push(path);
            continue;
        };
        if let Some(state) = state.as_deref_mut() {
            // What the written file includes from the tree (grep's colorize.c
            // is one `#include <colorize-posix.c>`): inputs of its compile.
            let directory = match path.rsplit_once('/') {
                Some((directory, _)) => directory.to_string(),
                None => String::new(),
            };
            for line in &content {
                let Some(captures) = WRITTEN_INCLUDE_RE.captures(line) else {
                    continue;
                };
                // `#include <@COLORIZE_SOURCE@>`: every value the substitution takes.
                let mut names = vec![captures[1].to_string()];
                if let Some(subst) = SUBST_NAME_RE.captures(&captures[1]) {
                    names = subst_values(package, &subst[1]);
                }
                for included in names {
                    if src.join(&directory).join(&included).is_file() {
                        state.generated_includes.insert(if directory.is_empty() {
                            included
                        } else {
                            format!("{directory}/{included}")
                        });
                    }
                }
            }
        }
        if content.iter().any(|line| line.contains('@')) {
            let mut rule = Rule::new("write_file", &name_in);
            attr(&mut rule, "out", format!("{path}.in"));
            attr(&mut rule, "content", content.clone());
            attr(&mut rule, "newline", "unix");
            rule.comments.push(format!(
                "{prefix}{mkname}: {}, written by its recipe; configure's values come from the autoconf results \
                 (@PACKAGE_VERSION@ is the quoted C literal).",
                source.path
            ));
            rule.load_from = Some("@bazel_skylib//rules:write_file.bzl".to_string());
            package.after.push(Statement::Rule(rule));
            let mut rule = Rule::new("autoconf_hdr", &name);
            attr(&mut rule, "out", path.as_str());
            attr(&mut rule, "mode", "subst");
            attr(&mut rule, "template", format!("{path}.in"));
            attr(&mut rule, "deps", vec![":autoconf"]);
            rule.load_from = Some("//autoconf:autoconf_hdr.bzl".to_string());
            package.after.push(Statement::Rule(rule));
        } else {
            let mut rule = Rule::new("write_file", &name);
            attr(&mut rule, "out", path.as_str());
            attr(&mut rule, "content", content.clone());
            attr(&mut rule, "newline", "unix");
            rule.comments
                .push(format!("{prefix}{mkname}: {}, written by its recipe.", source.path));
            rule.load_from = Some("@bazel_skylib//rules:write_file.bzl".to_string());
            package.after.push(Statement::Rule(rule));
        }
        out.push(path);
    }
    Ok((out, excluded))
}

/// The result names a lowered condition reads that no check produces (`produced_results`);
/// nothing while the produced results are not known yet.
pub(crate) fn unproduced(expr: Option<&str>, state: &ProjectState) -> Vec<String> {
    if state.produced_results.is_empty() {
        return Vec::new();
    }
    condition_names(expr.unwrap_or(""))
        .into_iter()
        .filter(|n| !state.produced_results.contains(n))
        .collect()
}

/// Python's truth of `lowered.expr`: present and not empty.
fn has_expr(lowered: &lower::Lowered) -> bool {
    lowered.expr.as_deref().is_some_and(|e| !e.is_empty())
}

/// Sources under an automake conditional: the ones a configure option
/// switches on go in a `select()` arm, the rest are `am_conditional`
/// decisions (ALWAYS, NEVER or a config_setting label).  Sources under a
/// condition over configure's results come back as `probe` (path -> expression).
#[allow(clippy::too_many_arguments)]
pub fn conditional_sources(
    sources: &[Source],
    state: &mut ProjectState,
    decisions: &mut Decisions,
    makefile_name: &str,
    owner: &str,
    am_text: &str,
    prefix: &str,
    notes: &mut Vec<String>,
) -> Result<ConditionalSources, DecisionError> {
    let mut probe: IndexMap<String, String> = IndexMap::new();
    let mut probe_arms: IndexMap<String, IndexMap<String, String>> = IndexMap::new(); // platform arm label -> path -> probe expression
    let mut included: Vec<Source> = Vec::new();
    let mut arms: Arms = IndexMap::new();
    for source in simplified_conditions(sources) {
        let Some(condition) = source.condition.clone().filter(|c| !c.is_empty()) else {
            continue;
        };
        if !ends_with_any(&source.path, &COMPILED_SUFFIXES) {
            continue;
        }
        let path = source_label(prefix, &source.path);
        let override_ = if state.src_conditions.contains_key(&condition) {
            decisions.optional(&format!("src_condition:{condition}"), "src_condition")?
        } else {
            None
        };
        if let Some(override_) = override_ {
            // The decisions file overrides a condition the converter derived (a gnulib.mk older
            // than the ports' gnulib tests a variable the port no longer sets): ALWAYS, NEVER or
            // an expression, as for an asked `src_condition:`.
            if override_.always() {
                included.push(source);
            } else if override_.never() {
                notes.push(format!(
                    "{owner}: {} left out (src_condition:{condition} is NEVER)",
                    source.path
                ));
            } else if let Some(expression) = override_.condition {
                probe.insert(path, expression);
            }
            continue;
        }
        if let Some(src_conds) = state.src_conditions.get(&condition).cloned() {
            // A condition over configure's results (AC_LIBOBJ's `if`, a computed source list):
            // a probe expression (autoconf_srcs), platform arms, or TRUE.
            let mut cond = df::disj(src_conds.iter().cloned());
            let mut lowered = lower::expression(&cond);
            if !lowered.ok() && !df::flag_atoms(&cond).is_empty() {
                // libpcap's `--with-pcap=TYPE` overrides the capture type the probes pick:
                // the sources as configure chooses them when the option is not given; the
                // override itself is not a select() dimension of the sources.
                let mut reduced = cond.clone();
                for option in df::option_names(&cond) {
                    reduced = df::substitute_option(&reduced, &option, None);
                }
                if df::flag_atoms(&reduced).is_empty() {
                    // The reduced condition is a probe expression or platform arms (pcap-usb-linux.c
                    // under `host_os in linux*` once --enable-usb's default is applied).
                    lowered = lower::expression(&reduced);
                    cond = reduced;
                    let options = df::option_names(&df::disj(src_conds.iter().cloned()));
                    let switches: Vec<String> = options.iter().map(|o| option_switch(state, o)).collect();
                    notes.push(format!(
                        "{owner}: {}: compiled as when {} is not given (the option's override of configure's choice \
                         is not modeled)",
                        source.path,
                        switches.join(" / ")
                    ));
                }
            }
            let missing = if lowered.ok() && has_expr(&lowered) {
                unproduced(lowered.expr.as_deref(), state)
            } else {
                Vec::new()
            };
            if lowered.ok() && lowered.expr.is_none() {
                included.push(source);
            } else if lowered.ok() && has_expr(&lowered) && !missing.is_empty() {
                // pcap-dag.c when `ac_cv_header_dagapi_h`: the check was left out by decision.
                notes.push(format!(
                    "{owner}: {} left out (its condition needs {}, which no check produces)",
                    source.path,
                    missing.join(", ")
                ));
            } else if lowered.ok() && has_expr(&lowered) {
                probe.insert(path, lowered.expr.clone().unwrap_or_default());
            } else if lower::platform_atoms(&cond) {
                // One arm per platform: a constant residual puts the source in the arm outright; a
                // probe residual (libpcap's pcap-netfilter-linux.c under `host_os in linux*` and
                // `ac_cv_netfilter_can_compile`) makes it a probe-conditioned source of that arm.
                let mut placed = true;
                for (label, residual) in lower::os_arms(&cond) {
                    if residual == Cond::FALSE {
                        continue;
                    }
                    if residual == Cond::TRUE {
                        if label != lower::DEFAULT_ARM {
                            arms.entry(label).or_default().push(path.clone());
                        } else {
                            included.push(source.clone());
                        }
                        continue;
                    }
                    let lowered_arm = lower::expression(&residual);
                    let arm_missing = unproduced(lowered_arm.expr.as_deref(), state);
                    if lowered_arm.ok() && has_expr(&lowered_arm) && !arm_missing.is_empty() {
                        notes.push(format!(
                            "{owner}: {} left out on {label} (its condition needs {}, which no check produces)",
                            source.path,
                            arm_missing.join(", ")
                        ));
                    } else if lowered_arm.ok() && has_expr(&lowered_arm) {
                        probe_arms
                            .entry(label)
                            .or_default()
                            .insert(path.clone(), lowered_arm.expr.clone().unwrap_or_default());
                    } else {
                        placed = false;
                    }
                }
                if !placed {
                    notes.push(format!(
                        "{owner}: {} left out (its condition, {}, cannot be expressed)",
                        source.path,
                        describe_in(state, &cond)
                    ));
                }
            } else {
                notes.push(format!(
                    "{owner}: {} left out (its condition, {}, cannot be expressed)",
                    source.path,
                    describe_in(state, &cond)
                ));
            }
            continue;
        }
        let am_cond = am_condition(&condition, state);
        let arm_label = conditional_arm(&condition, state);
        if let Some(arm_label) = arm_label {
            arms.entry(arm_label).or_default().push(path);
            continue;
        }
        let mut decision = am_decision(&condition, decisions)?;
        if decision.is_none()
            && let Some(am_cond) = &am_cond
            && !lower::platform_atoms(am_cond)
            && df::flag_atoms(am_cond).is_empty()
        {
            // A conditional over configure's results (ppp's `else` of `if WITH_LIBATM`, with
            // `with_atm` a decided variable): a probe-conditioned source, as a gl_CONDITIONAL's,
            // when the results it names exist (grep's USE_PCRE reads a shell variable: a decision).
            let lowered = lower::expression(am_cond);
            let missing = if lowered.ok() && has_expr(&lowered) {
                unproduced(lowered.expr.as_deref(), state)
            } else {
                Vec::new()
            };
            if lowered.ok() && lowered.expr.is_none() {
                included.push(source);
                continue;
            }
            if lowered.ok() && has_expr(&lowered) && missing.is_empty() {
                probe.insert(path, lowered.expr.clone().unwrap_or_default());
                continue;
            }
        }
        if decision.is_none() {
            let single = !condition.contains(" && ");
            let key = if single {
                condition.trim_start_matches('!')
            } else {
                condition.as_str()
            };
            let mut context = am_block(am_text, makefile_name, key);
            context.insert(
                "sources".to_string(),
                dec::ContextValue::List(vec![dec::ContextValue::Str(source.path.clone())]),
            );
            let mut request = dec::Request::new(
                format!("am_conditional:{key}"),
                "am_conditional",
                format!("{makefile_name} ({owner})"),
                format!(
                    "{} is compiled only `if {condition}`{}",
                    source.path,
                    am_cond
                        .as_ref()
                        .map(|c| format!(" ({})", describe_in(state, c)))
                        .unwrap_or_default()
                ),
            );
            request.context = context;
            decision = decisions.resolve(&request)?;
            if single {
                decision = invert_am_decision(decision, &condition);
            }
        }
        match decision {
            Some(decision) if !decision.never() => {
                if decision.always() {
                    included.push(source);
                } else if let Some(arm) = decision.arm {
                    arms.entry(arm).or_default().push(path);
                }
            }
            _ => notes.push(format!(
                "{owner}: {} left out (`if {condition}` undecided or never)",
                source.path
            )),
        }
    }
    Ok((included, arms, probe, probe_arms))
}

/// One `autoconf_srcs` rule of `probe_conditioned_srcs`, appended to the package; its label.
fn probe_rule(
    package: &mut Package,
    name: &str,
    sources: &IndexMap<String, String>,
    comment: &str,
    arm: Option<&str>,
) -> String {
    let mut sorted: Vec<(&String, &String)> = sources.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let srcs: IndexMap<String, AttrValue> = sorted
        .into_iter()
        .map(|(path, expression)| (path.clone(), AttrValue::from(expression.as_str())))
        .collect();
    let mut rule = Rule::new("autoconf_srcs", name);
    attr(&mut rule, "srcs", srcs);
    attr(&mut rule, "wrap", "include");
    attr(&mut rule, "deps", vec![":autoconf"]);
    if arm.is_some() {
        attr(&mut rule, "tags", vec!["manual"]);
    }
    rule.comments.push(comment.to_string());
    rule.load_from = Some("//autoconf:autoconf_srcs.bzl".to_string());
    package.after.push(Statement::Rule(rule));
    format!(":{name}")
}

/// `autoconf_srcs` targets for the sources compiled when a probe expression holds: one for
/// the sources of every platform, and one per platform arm (`probe_arms`) for the sources a
/// platform case and a probe both gate.  Returns the first's label and the arms' (arm label ->
/// target label); the owner lists them in `srcs` and `deps` (the arm ones in that arm of each
/// select), through which the sources reach the compiler.  An arm target's conditions name
/// checks only that platform's arm of the autoconf target runs (libpcap's netfilter probe under
/// `host_os = linux*`), so it is `manual`: a wildcard build elsewhere would fail evaluating
/// them, and the owner reaches it only in that arm.  Not `target_compatible_with`: that would
/// make any consumer listing it outside the arm incompatible too, and a wildcard build would
/// silently drop the consumer rather than report the misplaced dependency.
pub fn probe_conditioned_srcs(
    package: &mut Package,
    target: &str,
    probe: &IndexMap<String, String>,
    probe_arms: Option<&IndexMap<String, IndexMap<String, String>>>,
) -> (Option<String>, IndexMap<String, String>) {
    let label = if probe.is_empty() {
        None
    } else {
        Some(probe_rule(
            package,
            &format!("{target}_conditional_srcs"),
            probe,
            &format!("{target}: sources configure compiles when a check's result says so."),
            None,
        ))
    };
    let mut sorted_arms: Vec<(&String, &IndexMap<String, String>)> =
        probe_arms.map(|arms| arms.iter().collect()).unwrap_or_default();
    sorted_arms.sort_by(|a, b| a.0.cmp(b.0));
    let mut arm_labels: IndexMap<String, String> = IndexMap::new();
    for (arm, sources) in sorted_arms {
        let suffix = slug(arm.rsplit(':').next().unwrap_or(arm));
        let rule_label = probe_rule(
            package,
            &format!("{target}_conditional_srcs_{suffix}"),
            sources,
            &format!("{target}: sources configure compiles on {arm} when a check's result says so."),
            Some(arm),
        );
        arm_labels.insert(arm.clone(), rule_label);
    }
    (label, arm_labels)
}

/// Remember the `.h` files a target's recipes or `generated:` decisions write, by directory.
pub fn record_generated_headers(written: &[String], state: &mut ProjectState) {
    for path in written {
        if path.ends_with(".h") {
            let directory = dirname(path);
            let headers = state.generated_dir_headers.entry(directory).or_default();
            if !headers.contains(path) {
                headers.push(path.clone());
            }
        }
    }
}

/// The generated headers of the directories `srcs` are in (automake's -I. reaches them).
pub fn directory_generated_headers(srcs: &[String], state: &ProjectState) -> IndexSet<String> {
    let dirs: IndexSet<String> = srcs.iter().map(|p| dirname(p)).collect();
    dirs.iter()
        .flat_map(|d| state.generated_dir_headers.get(d).into_iter().flatten().cloned())
        .collect()
}

/// A srcs list, plus one `select()` per configure option for conditional sources.  A source
/// two options both add (ppp's tls.c under `if PPP_WITH_EAPTLS` and `if PPP_WITH_PEAP`) would be
/// listed twice with both on, which Bazel rejects: it moves to one select() over a
/// `config_setting_group` matching any of them, declared in `package`.
pub fn srcs_value(srcs: &[String], arms: &Arms, package: Option<&mut Package>) -> AttrValue {
    if arms.is_empty() {
        return AttrValue::from(srcs.to_vec());
    }
    let mut arms: Arms = arms
        .iter()
        .map(|(label, paths)| {
            let kept: Vec<String> = paths.iter().filter(|p| !srcs.contains(p)).cloned().collect();
            (label.clone(), kept)
        })
        .filter(|(_, paths)| !paths.is_empty())
        .collect();
    if let Some(package) = package {
        let mut by_labels: IndexMap<Vec<String>, Vec<String>> = IndexMap::new();
        let all_paths: BTreeSet<String> = arms.values().flatten().cloned().collect();
        for path in all_paths {
            let mut labels: Vec<String> = arms
                .iter()
                .filter(|(label, paths)| paths.contains(&path) && !label.starts_with('!'))
                .map(|(label, _)| label.clone())
                .collect();
            labels.sort();
            if labels.len() > 1 {
                by_labels.entry(labels).or_default().push(path);
            }
        }
        for (labels, paths) in &by_labels {
            let name = labels
                .iter()
                .map(|label| {
                    let short = slug(label.rsplit(':').next().unwrap_or(label));
                    short.strip_suffix("_enabled").unwrap_or(&short).to_string()
                })
                .collect::<Vec<String>>()
                .join("_or_")
                + "_any";
            if !has_rule(package, &name) {
                let mut rule = Rule::new("selects.config_setting_group", &name);
                attr(&mut rule, "match_any", labels.clone());
                rule.comments
                    .push("Sources two options both compile: either setting adds them once.".to_string());
                rule.load_from = Some("@bazel_skylib//lib:selects.bzl".to_string());
                rule.load_symbol = Some("selects".to_string());
                package.after.push(Statement::Rule(rule));
            }
            for label in labels {
                if let Some(remaining) = arms.get_mut(label) {
                    remaining.retain(|p| !paths.contains(p));
                }
            }
            arms.retain(|_, ps| !ps.is_empty());
            arms.insert(format!(":{name}"), paths.clone());
        }
    }
    // One select() per option: two options can be on at once, which Bazel
    // rejects as an ambiguous match within one select().
    let sorted = |words: &[String]| {
        let mut out = words.to_vec();
        out.sort();
        out
    };
    let selects = arm_selects(&arms, &sorted).join(" + ");
    AttrValue::Raw(Raw::new(format!("{} + {selects}", list_literal(srcs, "    "))))
}

/// The headers next to a program's sources in subdirectories of a
/// non-recursive Makefile.am (make's `src/`, pkgconf's `cli/`): no headers
/// library serves them, so they are private sources of the program.  The
/// glob is one top-level constant shared by the programs of those
/// directories (coreutils has a hundred), named after them.
pub fn with_headers(package: &mut Package, src: &Path, srcs_value: AttrValue, dirs: &[String]) -> Raw {
    let name = dirs
        .iter()
        .map(|d| slug(d).to_uppercase())
        .collect::<Vec<String>>()
        .join("_")
        + "_HDRS";
    let declared = package
        .before
        .iter()
        .chain(package.after.iter())
        .any(|st| matches!(st, Statement::Assign(assign) if assign.name == name));
    if !declared {
        let mut assign = Assign::new(
            name.clone(),
            headers_glob(header_patterns(src, dirs, ".h"), Vec::<String>::new(), ""),
        );
        assign.comments.push(format!(
            "The headers under {}/: private sources of each program there, which no headers library serves.",
            dirs.join(", ")
        ));
        package.after.push(Statement::Assign(assign));
    }
    let text = match srcs_value {
        AttrValue::List(items) => {
            let items: Vec<String> = items.iter().filter_map(|i| i.as_str().map(str::to_string)).collect();
            list_literal(&items, "    ")
        }
        AttrValue::Raw(raw) => raw.text,
        other => panic!("a srcs value is a list or a Raw expression, not {other:?}"),
    };
    Raw::new(format!("{text} + {name}"))
}

/// Unconditional BUILT_SOURCES (headers the sources include) not already among a target's sources.
pub fn built_sources(mk: &Makefile, included: &[Source]) -> Vec<Source> {
    let listed: IndexSet<&str> = included.iter().map(|s| s.path.as_str()).collect();
    mk.built_sources
        .iter()
        .filter(|(name, cond)| cond.is_none() && !name.starts_with('$') && !listed.contains(name.as_str()))
        .map(|(name, _)| Source {
            path: name.clone(),
            condition: None,
            module: None,
            extra: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::install_dirs::expand_install_dirs;
    use crate::translate::{FlagInfo, value_option_parts};

    /// `tests/helpers.py`'s `must`: the value a test expects a lookup to have found.
    fn must<T>(value: Option<T>) -> T {
        value.expect("a value the test expects to be there")
    }

    /// `tests/helpers.py`'s `write`: a fixture file, directories created.
    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    /// `ProjectState()`: `Default::default`, which the inherent `default(name)` method shadows.
    fn new_state() -> ProjectState {
        <ProjectState as Default>::default()
    }

    /// `Decisions.from_text(text)` with its default source name.
    fn from_text(text: &str) -> Decisions {
        Decisions::from_text(text, "<decisions>").expect("the decisions parse")
    }

    /// The rules among the statements after the package's targets, by name.
    fn rules_by_name(package: &Package) -> IndexMap<String, Rule> {
        package
            .after
            .iter()
            .filter_map(|s| match s {
                Statement::Rule(rule) => Some((rule.name.clone(), rule.clone())),
                _ => None,
            })
            .collect()
    }

    /// A rule as (kind, name, attrs, comments, load_from).
    type RuleRow = (String, String, IndexMap<String, AttrValue>, Vec<String>, Option<String>);

    /// The rules after the package's targets as rows.
    fn rule_rows(package: &Package) -> Vec<RuleRow> {
        package
            .after
            .iter()
            .filter_map(|s| match s {
                Statement::Rule(r) => Some((
                    r.kind.clone(),
                    r.name.clone(),
                    r.attrs.clone(),
                    r.comments.clone(),
                    r.load_from.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    fn source(path: &str, condition: Option<&str>) -> Source {
        Source {
            path: path.to_string(),
            condition: condition.map(str::to_string),
            module: None,
            extra: false,
        }
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn attrs(items: &[(&str, AttrValue)]) -> IndexMap<String, AttrValue> {
        items.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    fn arms(items: &[(&str, &[&str])]) -> Arms {
        items.iter().map(|(k, v)| (k.to_string(), strs(v))).collect()
    }

    fn lang_standard_args(main: &Target) -> Vec<Vec<AttrValue>> {
        main.checks
            .iter()
            .filter_map(|c| c.as_call())
            .filter(|c| c.fn_name == "checks.AC_LANG_STANDARD")
            .map(|c| c.args.clone())
            .collect()
    }

    // -- translate_test.py ---------------------------------------------------------------------

    /// The `require_standards` half of translate_test.py's test: the state is the one the
    /// Translator leaves (`AX_CXX_COMPILE_STDCXX([17])`, `AC_PROG_CC_C99`, `CFLAGS=-std=gnu11`),
    /// set by hand; the script's CFLAGS come later on the compile line and override the macro's pin.
    #[test]
    fn test_language_standards() {
        let mut state = new_state();
        state.c_standard = Some("gnu11".to_string());
        state.cxx_standard = None;
        state.required_standards = ["c++17", "c99"].into_iter().map(str::to_string).collect();
        state.pinned_standards = [("C", "gnu99"), ("CXX", "c++17")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut main = Target::new("autoconf");
        main.checks.push(CheckItem::Call(
            Call::new("checks.AX_CXX_COMPILE_STDCXX").arg("17").arg("noext"),
        ));
        main.checks
            .push(CheckItem::Call(Call::new("checks.AC_LANG_STANDARD").arg("c99")));
        let mut notes: Vec<String> = Vec::new();
        require_standards(&mut main, &mut state, &mut notes);
        assert_eq!(
            state.pinned_standards,
            [("C", "gnu11"), ("CXX", "c++17")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<IndexMap<String, String>>()
        );
        assert_eq!(state.standard_origins["C"], "CFLAGS: -std=gnu11");
        assert_eq!(
            lang_standard_args(&main),
            vec![vec![AttrValue::from("c99")], vec![AttrValue::from("gnu11")]]
        );
        assert_eq!(
            notes,
            vec!["CFLAGS passes -std=gnu11: every target and check compiles in that mode"]
        );
    }

    #[test]
    fn test_replace_lowers_to_nonzero_and_src_condition_override() {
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
        let mut state = new_state();
        state.src_conditions.insert(
            "GL_COND_OBJ_REALLOC".to_string(),
            vec![eq("REPLACE_REALLOC_FOR_REALLOC_POSIX", "1")],
        );
        let sources = vec![source("realloc.c", Some("GL_COND_OBJ_REALLOC"))];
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
        assert!(included.is_empty());
        assert!(arms.is_empty());
        assert_eq!(
            probe,
            IndexMap::from([(
                "lib/realloc.c".to_string(),
                "REPLACE_REALLOC_FOR_REALLOC_POSIX!=0".to_string()
            )])
        );
        let mut decided = from_text("DECISIONS = {\"src_condition:GL_COND_OBJ_REALLOC\": ALWAYS}");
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
            included.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            vec!["realloc.c"]
        );
        assert!(arms.is_empty());
        assert!(probe.is_empty());
        assert!(decided.unused().is_empty()); // the override counts as used
    }

    #[test]
    fn test_negated_and_compound_automake_conditionals() {
        let mut decisions = from_text(
            "DECISIONS = {\"am_conditional:WITH_SRP\": NEVER, \"am_conditional:PPP_WITH_CHAPMS\": \":chapms_enabled\"}",
        );
        assert!(must(am_decision("!PPP_WITH_CHAPMS && WITH_SRP", &mut decisions).unwrap()).never());
        assert!(must(am_decision("!WITH_SRP", &mut decisions).unwrap()).always());
        assert_eq!(
            must(am_decision("!PPP_WITH_CHAPMS", &mut decisions).unwrap())
                .arm
                .as_deref(),
            Some("!:chapms_enabled")
        );
        let sources = vec![
            source("tls.c", Some("PPP_WITH_EAPTLS")),
            source("tls.c", Some("!PPP_WITH_EAPTLS && PPP_WITH_PEAP")),
            source("crypto_ms.c", Some("PPP_WITH_CHAPMS")),
            source("crypto_ms.c", Some("!PPP_WITH_CHAPMS && WITH_SRP")),
        ];
        // crypto_ms.c too: under CHAPMS, else under SRP, is under CHAPMS or SRP.
        assert_eq!(
            simplified_conditions(&sources)
                .iter()
                .map(|s| s.condition.clone().unwrap())
                .collect::<Vec<_>>(),
            vec!["PPP_WITH_EAPTLS", "PPP_WITH_PEAP", "PPP_WITH_CHAPMS", "WITH_SRP"]
        );
        let mut state = new_state();
        state
            .am_conditionals
            .insert("WITH_LIBATM".to_string(), Cond::eq_by_value("with_atm", "yes"));
        let mut notes: Vec<String> = Vec::new();
        let mut all = vec![source("text2qos.c", Some("!WITH_LIBATM"))];
        all.extend(sources);
        let (included, arms, probe, _probe_arms) = conditional_sources(
            &all,
            &mut state,
            &mut decisions,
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
        assert_eq!(arms, arms_of(&[(":chapms_enabled", &["pppd/crypto_ms.c"])]));
        assert!(included.is_empty());
        assert!(notes.iter().any(|n| n.contains("tls.c")), "{notes:?}"); // EAPTLS / PEAP undecided here: left out, noted
    }

    fn arms_of(items: &[(&str, &[&str])]) -> Arms {
        arms(items)
    }

    #[test]
    fn test_platform_arm_probe_sources_build_on_their_platform_alone() {
        let mut state = new_state();
        state.src_conditions.insert(
            "NETFILTER".to_string(),
            vec![df::conj([
                Cond::host_os(&["linux*"]),
                Cond::truthy("ac_cv_netfilter_can_compile"),
            ])],
        );
        state
            .src_conditions
            .insert("HAVE_DAG".to_string(), vec![Cond::truthy("ac_cv_header_dagapi_h")]);
        state.produced_results = ["ac_cv_netfilter_can_compile", "ac_cv_header_dagapi_h"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let mut notes: Vec<String> = Vec::new();
        let (included, arms, probe, probe_arms) = conditional_sources(
            &[
                source("pcap-netfilter-linux.c", Some("NETFILTER")),
                source("pcap-dag.c", Some("HAVE_DAG")),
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
        assert!(included.is_empty());
        assert!(arms.is_empty());
        assert_eq!(
            probe,
            IndexMap::from([("pcap-dag.c".to_string(), "ac_cv_header_dagapi_h".to_string())])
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
        assert_eq!(label.as_deref(), Some(":pcap_conditional_srcs"));
        assert_eq!(
            arm_labels,
            IndexMap::from([(
                "@platforms//os:linux".to_string(),
                ":pcap_conditional_srcs_linux".to_string()
            )])
        );
        let rules = rules_by_name(&package);
        assert!(!rules["pcap_conditional_srcs"].attrs.contains_key("tags"));
        assert_eq!(
            rules["pcap_conditional_srcs_linux"].attrs["tags"],
            AttrValue::from(vec!["manual"])
        );
        assert!(
            !rules["pcap_conditional_srcs_linux"]
                .attrs
                .contains_key("target_compatible_with")
        );
        assert_eq!(
            rules["pcap_conditional_srcs"].attrs["srcs"],
            AttrValue::Dict(IndexMap::from([(
                "pcap-dag.c".to_string(),
                AttrValue::from("ac_cv_header_dagapi_h")
            )]))
        );
    }

    /// The `written_content` asserts of translate_test.py's test; the rest drives automake's
    /// `_programs_tree`.
    #[test]
    fn test_written_sources() {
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
    }

    /// translate_test.py's test without its `_option_rules` / `_template_var_toolchains` asserts
    /// (those live in the project / automake modules).
    #[test]
    fn test_value_option_becomes_a_string_flag_and_a_template_variable() {
        let optval = df::Value::reference(&format!("{}runtime_dir", df::OPTVAL_PREFIX));
        let given = Cond::flag("runtime_dir");
        let decisions = vec![
            df::Assignment {
                cond: given.clone(),
                value: optval.clone(),
                text: "PPPD_RUNTIME_DIR=\"$with_runtime_dir\"".to_string(),
            },
            df::Assignment {
                cond: df::neg(given.clone()),
                value: df::Value::lit("${runstatedir}/pppd"),
                text: "PPPD_RUNTIME_DIR=\"${runstatedir}/pppd\"".to_string(),
            },
        ];
        let parts = must(value_option_parts(&decisions));
        assert_eq!(parts.0, "runtime_dir");
        assert_eq!(
            parts.1.iter().map(|d| d.text.clone()).collect::<Vec<_>>(),
            vec![decisions[1].text.clone()]
        );
        // Not that shape: the given arm assigns something else, or a platform is mixed in.
        assert!(
            value_option_parts(&[
                df::Assignment {
                    cond: given.clone(),
                    value: df::Value::lit("yes"),
                    text: String::new()
                },
                decisions[1].clone()
            ])
            .is_none()
        );
        assert!(
            value_option_parts(&[
                df::Assignment {
                    cond: df::conj([given.clone(), Cond::host_os(&["linux*"])]),
                    value: optval,
                    text: String::new()
                },
                decisions[1].clone()
            ])
            .is_none()
        );
        assert_eq!(
            expand_install_dirs("${runstatedir}/pppd", None),
            "/usr/local/var/run/pppd"
        );
        let version = IndexMap::from([("VERSION".to_string(), "2.5.2".to_string())]);
        assert_eq!(
            expand_install_dirs("${libdir}/pppd/$VERSION", Some(&version)),
            "/usr/local/lib/pppd/2.5.2"
        );
        let package_name = IndexMap::from([("PACKAGE".to_string(), "ppp".to_string())]);
        assert_eq!(
            expand_install_dirs("$(datadir)/$(PACKAGE)/x", Some(&package_name)),
            "/usr/local/share/ppp/x"
        );
        assert_eq!(expand_install_dirs("${unknown}/y", None), "${unknown}/y");

        let mut state = new_state();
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
        // The Makefile's `-DPPPD_RUNTIME_DIR='"@PPPD_RUNTIME_DIR@"'`: the make variable, escaped as
        // a C string, and no cppflag decision asked.
        state
            .template_vars
            .insert("PPPD_RUNTIME_DIR".to_string(), "runtime_dir".to_string());
        let mk = gnulibmk::parse(
            "pppd_CPPFLAGS = -DPPPD_RUNTIME_DIR='\"@PPPD_RUNTIME_DIR@\"' -DPPPD_VERSION='\"@VERSION@\"'\n",
        );
        let mut asked = Decisions::default();
        let mut notes: Vec<String> = Vec::new();
        let (defines, ..) = preprocessor_flags(&mk, "pppd", "pppd", &mut notes, &mut state, &mut asked).unwrap();
        assert!(defines.contains(&"PPPD_RUNTIME_DIR=\"\\\"$(PPPD_RUNTIME_DIR)\\\"\"".to_string()));
        assert_eq!(
            asked.pending.keys().cloned().collect::<Vec<_>>(),
            vec!["cppflag:pppd:PPPD_VERSION"]
        );
        assert_eq!(
            notes,
            vec![
                "pppd/Makefile.am: pppd_CPPFLAGS -DPPPD_VERSION='\"@VERSION@\"' left out (cppflag decision missing or IGNORE)"
            ]
        );
    }

    #[test]
    fn test_define_of_a_literal_substitution_in_a_hand_written_makefile() {
        // BIND: `VERSION=@BIND9_VERSION@` and `-DVERSION=\"${VERSION}\"` on an object's rule; the
        // decision a computed one asks for names the Makefile.in.
        let mut mk = gnulibmk::parse(
            "VERSION=@PKG_VERSION@\nSRCID=@PKG_SRCID@\nlibx_a_CPPFLAGS = -DVERSION=\\\"${VERSION}\\\" -DSRCID=${SRCID}\n",
        );
        mk.file_name = "Makefile.in".to_string();
        let mut state = new_state();
        state
            .literal_substs
            .insert("PKG_VERSION".to_string(), "9.11".to_string());
        let mut decisions = from_text("DECISIONS = {}");
        let mut notes: Vec<String> = Vec::new();
        let (defines, ..) = preprocessor_flags(&mk, "libx_a", "lib/x", &mut notes, &mut state, &mut decisions).unwrap();
        // Bazel tokenizes local_defines like a shell, as make's recipe does: the C string "9.11".
        assert_eq!(defines, vec!["VERSION=\\\"9.11\\\""]);
        assert_eq!(
            notes,
            ["lib/x/Makefile.in: libx_a_CPPFLAGS -DSRCID=${SRCID} left out (cppflag decision missing or IGNORE)"]
        );
        assert_eq!(decisions.pending["cppflag:lib/x:SRCID"].where_, "lib/x/Makefile.in");
    }

    #[test]
    fn test_conditional_flag_variable_spelled_out_into_the_arm() {
        let mk = gnulibmk::parse(
            "AM_CFLAGS = -Wall -fno-builtin\nbin_PROGRAMS = tool\ntool_SOURCES = tool.c\nif WITH_Z\ntool_CFLAGS = \
             $(AM_CFLAGS) $(ZLIB_CFLAGS) $(HOST_CFLAGS)\nendif\n",
        );
        let mut state = new_state();
        state
            .literal_substs
            .insert("ZLIB_CFLAGS".to_string(), "-DZ_API=32".to_string());
        let mut decisions = from_text("DECISIONS = {\"am_conditional:WITH_Z\": \":z_enabled\"}");
        let mut notes: Vec<String> = Vec::new();
        let (defines, copts, standards, includes, copt_arms, define_arms, include_arms) =
            preprocessor_flags(&mk, "tool", "", &mut notes, &mut state, &mut decisions).unwrap();
        // AM_CFLAGS applies to every target unconditionally; its expansion under the conditional
        // adds nothing to the arm.
        assert!(defines.is_empty());
        assert_eq!(copts, vec!["-fno-builtin"]);
        assert!(standards.is_empty());
        assert!(includes.is_empty());
        assert_eq!(define_arms, arms(&[(":z_enabled", &["Z_API=32"])]));
        assert!(copt_arms.is_empty());
        assert!(include_arms.is_empty());
        assert!(
            notes
                .iter()
                .filter(|n| n.contains("left out") && n.contains("ALWAYS"))
                .count()
                == 0
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("$(HOST_CFLAGS)") && n.contains("only configure"))
        );
    }

    // -- the module's own ------------------------------------------------------------------------

    #[test]
    fn test_joined_options() {
        assert_eq!(
            joined_options(&strs(&["-I", "inc", "-DX", "-D", "Y=1", "-I"])),
            strs(&["-Iinc", "-DX", "-DY=1", "-I"])
        );
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            joined_options(&[
                pair("-I", "A"),
                pair("inc", "A"),
                pair("-D", "A"),
                pair("Y", "B"),
                pair("-I", "B"),
                pair("x", "B")
            ]),
            vec![pair("-Iinc", "A"), pair("-D", "A"), pair("Y", "B"), pair("-Ix", "B")]
        );
    }

    #[test]
    fn test_single_arm() {
        let split = |items: &[(&str, Cond)]| -> IndexMap<String, Cond> {
            items.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
        };
        assert_eq!(single_arm(None), None);
        assert_eq!(
            single_arm(Some(&split(&[
                (":x_enabled", Cond::TRUE),
                (lower::DEFAULT_ARM, Cond::FALSE)
            ])))
            .as_deref(),
            Some(":x_enabled")
        );
        assert_eq!(
            single_arm(Some(&split(&[
                (":x_enabled", Cond::FALSE),
                (":y", Cond::FALSE),
                (lower::DEFAULT_ARM, Cond::TRUE)
            ])))
            .as_deref(),
            Some("!:x_enabled,:y")
        );
        assert_eq!(single_arm(Some(&split(&[(lower::DEFAULT_ARM, Cond::TRUE)]))), None);
        assert_eq!(
            single_arm(Some(&split(&[
                (":x", Cond::TRUE),
                (":y", Cond::TRUE),
                (lower::DEFAULT_ARM, Cond::FALSE)
            ]))),
            None
        );
        assert_eq!(
            single_arm(Some(&split(&[
                (":x", Cond::truthy("a")),
                (lower::DEFAULT_ARM, Cond::FALSE)
            ]))),
            None
        );
        assert_eq!(single_arm(Some(&IndexMap::new())), None);
    }

    #[test]
    fn test_arm_dict_and_arm_selects() {
        assert_eq!(
            arm_dict(":x_enabled", &strs(&["a.c"])),
            arms(&[(":x_enabled", &["a.c"]), (lower::DEFAULT_ARM, &[])])
        );
        assert_eq!(
            arm_dict("!:x_enabled,:y_enabled", &strs(&["a.c"])),
            arms(&[(":x_enabled", &[]), (":y_enabled", &[]), (lower::DEFAULT_ARM, &["a.c"])])
        );
        assert_eq!(
            arm_selects(&arms(&[(":z", &["b", "a", "a"]), (":a", &["q"])]), &sorted_unique),
            vec![
                "select({\n        \":a\": [\"q\"],\n        \"//conditions:default\": [],\n    })",
                "select({\n        \":z\": [\n            \"a\",\n            \"b\",\n        ],\n        \
                 \"//conditions:default\": [],\n    })",
            ]
        );
    }

    #[test]
    fn test_attribute_values() {
        assert_eq!(
            includes_value(&strs(&["src"]), &IndexMap::new()),
            AttrValue::from(vec!["src"])
        );
        assert_eq!(
            includes_value(
                &strs(&["src", "lib"]),
                &arms(&[("@platforms//os:windows", &["src/w32/include", "src/w32/include"])])
            ),
            AttrValue::Raw(Raw::new(
                "[\n        \"src\",\n        \"lib\",\n    ] + select({\n        \"@platforms//os:windows\": \
                 [\"src/w32/include\"],\n        \"//conditions:default\": [],\n    })"
            ))
        );
        assert_eq!(
            defines_value(&strs(&["HAVE_CONFIG_H"]), &IndexMap::new()),
            AttrValue::from(vec!["HAVE_CONFIG_H"])
        );
        assert_eq!(
            defines_value(
                &strs(&["X=\"\\\"/run/pppd\\\"\"", "Y"]),
                &arms(&[("!:p_enabled", &["Z=1"])])
            ),
            AttrValue::Raw(Raw::new(
                "[\n        \"X=\\\"\\\\\\\"/run/pppd\\\\\\\"\\\"\",\n        \"Y\",\n    ] + select({\n        \
                 \":p_enabled\": [],\n        \"//conditions:default\": [\"Z=1\"],\n    })"
            ))
        );
        assert_eq!(copts_value(&[], &IndexMap::new()).text, "NO_WARNINGS");
        assert_eq!(
            copts_value(&strs(&["-fno-builtin"]), &arms(&[(":z", &["-mavx2", "-mavx"])])).text,
            "NO_WARNINGS + [\"-fno-builtin\"] + select({\n        \":z\": [\n            \"-mavx\",\n            \
             \"-mavx2\",\n        ],\n        \"//conditions:default\": [],\n    })"
        );
    }

    #[test]
    fn test_sed_rewrites() {
        assert_eq!(
            sed_rewrites(&strs(&[
                "sed -e 's|@GUARD@|X|g' -e 's|__inline|inline|' -e 's|A|$(B)|g' -e '/HAVE_FOO/d' -e '/a.b/d' < $< > $@"
            ])),
            IndexMap::from([
                ("__inline".to_string(), "inline".to_string()),
                ("HAVE_FOO".to_string(), "// HAVE_FOO".to_string()),
            ])
        );
    }

    #[test]
    fn test_configmake_content() {
        let mk = gnulibmk::parse("pkgdatadir = $(datadir)/foo\nbin_PROGRAMS = x\n");
        let mut state = new_state();
        state.tarname = "foo".to_string();
        assert_eq!(
            configmake_content(
                &strs(&[
                    "{ echo '/* DO NOT EDIT! GENERATED AUTOMATICALLY! */'; \\",
                    "  echo '#define PKGDATADIR \"$(pkgdatadir)\"'; \\",
                    "  printf '#define BINDIR %s\\n' $(bindir_c_make); \\",
                    "  printf '#define LIBDIR %s\\n' $(libdir_c_make); \\",
                    "} > $@-t",
                ]),
                &mk,
                &state
            ),
            Some(strs(&[
                "/* DO NOT EDIT! GENERATED AUTOMATICALLY! */",
                "#define PKGDATADIR \"/usr/local/share/foo\"",
                "#define BINDIR \"/usr/local/bin\"",
                "#define LIBDIR \"/usr/local/lib\"",
            ]))
        );
        assert_eq!(
            configmake_content(
                &strs(&["echo '#define X \"$(unknown)\"'; printf '#define BINDIR %s\\n' $(bindir_c_make)"]),
                &mk,
                &state
            ),
            Some(strs(&["#define X \"\"", "#define BINDIR \"/usr/local/bin\""]))
        );
        assert_eq!(configmake_content(&strs(&["echo 'hello'"]), &mk, &state), None);
        assert_eq!(
            configmake_content(&strs(&["echo '#define X \"$(pkgdatadir)@Y@\"'"]), &mk, &state),
            None
        );
    }

    #[test]
    fn test_written_content() {
        assert_eq!(
            written_content(&strs(&[
                "echo '#define V $(VERSION)' > $@",
                "echo 'x%%y\\t' >> $@",
                "printf 'x%%y\\t\\\\n' >> $@",
            ])),
            Some(strs(&["#define V @VERSION@", "x%%y\\t", "x%y\t\\", ""]))
        );
        assert_eq!(written_content(&strs(&["echo '$(srcdir)' > $@"])), None);
        assert_eq!(written_content(&strs(&["rm -f $@"])), None);
    }

    #[test]
    fn test_subst_values() {
        let mut package = Package::new("", "");
        let mut target = Target::new("autoconf");
        target.checks.push(CheckItem::Call(
            Call::new("checks.AC_SUBST")
                .arg("COLORIZE_SOURCE")
                .arg("'colorize-posix.c'"),
        ));
        target
            .checks
            .push(CheckItem::Call(Call::new("checks.AC_SUBST").arg("OTHER").arg("x")));
        target.arm("@platforms//os:windows", None).push(CheckItem::Call(
            Call::new("checks.AC_SUBST")
                .arg("COLORIZE_SOURCE")
                .arg("colorize-w32.c"),
        ));
        package.targets.push(target);
        assert_eq!(
            subst_values(&package, "COLORIZE_SOURCE"),
            strs(&["colorize-posix.c", "colorize-w32.c"])
        );
    }

    #[test]
    fn test_invert_am_decision() {
        let word = |w: &str| Some(am_word("k", w));
        let arm = || {
            let mut d = Decision::new("am_conditional", "k");
            d.arm = Some(":x".to_string());
            Some(d)
        };
        assert_eq!(
            must(invert_am_decision(word("ALWAYS"), "!X")).word.as_deref(),
            Some("NEVER")
        );
        assert_eq!(
            must(invert_am_decision(word("NEVER"), "!X")).word.as_deref(),
            Some("ALWAYS")
        );
        assert_eq!(must(invert_am_decision(arm(), "!X")).arm.as_deref(), Some("!:x"));
        assert_eq!(must(invert_am_decision(arm(), "X")).arm.as_deref(), Some(":x"));
        assert_eq!(invert_am_decision(None, "!X"), None);
    }

    #[test]
    fn test_simplified_conditions() {
        let simplified = simplified_conditions(&[
            source("a.c", Some("X")),
            source("a.c", Some("!X")),
            source("b.c", Some("!X && Y")),
            source("c.c", None),
        ]);
        assert_eq!(
            simplified
                .iter()
                .map(|s| (s.path.as_str(), s.condition.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("a.c", Some("X")),
                ("a.c", None),
                ("b.c", Some("!X && Y")),
                ("c.c", None)
            ]
        );
    }

    #[test]
    fn test_built_sources() {
        let mk = gnulibmk::parse(
            "BUILT_SOURCES = version.h $(GEN) parse.h\nif COND\nBUILT_SOURCES += cond.h\nendif\nbin_PROGRAMS = \
             x\nx_SOURCES = parse.h a.c\n",
        );
        assert_eq!(
            built_sources(&mk, &[source("parse.h", None)]),
            vec![source("version.h", None)]
        );
    }

    #[test]
    fn test_generated_headers_by_directory() {
        let mut state = new_state();
        record_generated_headers(
            &strs(&["src/version.h", "lib/x.c", "top.h", "src/version.h", "src/other.h"]),
            &mut state,
        );
        assert_eq!(
            state.generated_dir_headers,
            IndexMap::from([
                ("src".to_string(), strs(&["src/version.h", "src/other.h"])),
                (String::new(), strs(&["top.h"])),
            ])
        );
        let mut found: Vec<String> = directory_generated_headers(&strs(&["src/a.c", "b.c", "src/c.c"]), &state)
            .into_iter()
            .collect();
        found.sort();
        assert_eq!(found, strs(&["src/other.h", "src/version.h", "top.h"]));
    }

    #[test]
    fn test_record_makefile_standards() {
        let mut state = new_state();
        record_makefile_standards(&strs(&["-std=gnu99", "-std=c++17", "-std=c11"]), &mut state);
        assert_eq!(
            state.makefile_standards,
            IndexMap::from([
                ("C".to_string(), "c11".to_string()),
                ("CXX".to_string(), "c++17".to_string())
            ])
        );
    }

    #[test]
    fn test_srcs_value() {
        assert_eq!(
            srcs_value(&strs(&["a.c"]), &IndexMap::new(), None),
            AttrValue::from(vec!["a.c"])
        );
        assert_eq!(
            srcs_value(
                &strs(&["a.c"]),
                &arms(&[(":x_enabled", &["b.c", "a.c"]), ("!:y_enabled", &["c.c"])]),
                None
            ),
            AttrValue::Raw(Raw::new(
                "[\"a.c\"] + select({\n        \":y_enabled\": [],\n        \"//conditions:default\": [\"c.c\"],\n    \
                 }) + select({\n        \":x_enabled\": [\"b.c\"],\n        \"//conditions:default\": [],\n    })"
            ))
        );
        let mut package = Package::new("", "");
        assert_eq!(
            srcs_value(
                &strs(&["a.c"]),
                &arms(&[(":eaptls_enabled", &["tls.c", "e.c"]), (":peap_enabled", &["tls.c"])]),
                Some(&mut package)
            ),
            AttrValue::Raw(Raw::new(
                "[\"a.c\"] + select({\n        \":eaptls_enabled\": [\"e.c\"],\n        \"//conditions:default\": \
                 [],\n    }) + select({\n        \":eaptls_or_peap_any\": [\"tls.c\"],\n        \
                 \"//conditions:default\": [],\n    })"
            ))
        );
        let mut expected = Rule::new("selects.config_setting_group", "eaptls_or_peap_any");
        expected.attrs.insert(
            "match_any".to_string(),
            AttrValue::from(vec![":eaptls_enabled", ":peap_enabled"]),
        );
        expected
            .comments
            .push("Sources two options both compile: either setting adds them once.".to_string());
        expected.load_from = Some("@bazel_skylib//lib:selects.bzl".to_string());
        expected.load_symbol = Some("selects".to_string());
        assert_eq!(package.after, vec![Statement::Rule(expected)]);
    }

    #[test]
    fn test_with_headers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("src/x.h"), "");
        write(&root.join("cli/y.h"), "");
        let mut package = Package::new("", "");
        let first = with_headers(
            &mut package,
            root,
            AttrValue::from(vec!["a.c", "b.c"]),
            &strs(&["src", "cli"]),
        );
        assert_eq!(
            first.text,
            "[\n        \"a.c\",\n        \"b.c\",\n    ] + SRC_CLI_HDRS"
        );
        let Statement::Assign(assign) = &package.after[0] else {
            panic!("an assignment");
        };
        assert_eq!(assign.name, "SRC_CLI_HDRS");
        assert_eq!(
            assign.value,
            AttrValue::Raw(Raw::new(
                "glob(\n    [\n        \"src/**/*.h\",\n        \"cli/**/*.h\",\n    ],\n    allow_empty = True,\n)"
            ))
        );
        assert_eq!(
            assign.comments,
            vec![
                "The headers under src, cli/: private sources of each program there, which no headers library serves."
            ]
        );
        let second = with_headers(
            &mut package,
            root,
            AttrValue::Raw(Raw::new("X + Y")),
            &strs(&["src", "cli"]),
        );
        assert_eq!(second.text, "X + Y + SRC_CLI_HDRS");
        assert_eq!(package.after.len(), 1);
    }

    #[test]
    fn test_textual_includes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join("lib/regex.c"),
            "#include \"regcomp.c\"\n#include <config.h>\n  # include \"tables.def\"\n",
        );
        write(&root.join("lib/regcomp.c"), "#include \"lib/deep.c\"\n");
        write(
            &root.join("lib/deep.c"),
            "#include \"regex.c\"\n#include \"../missing.c\"\n",
        );
        write(&root.join("lib/tables.def"), "X(1)\n");
        write(&root.join("lib/pow_uj.c"), "#include \"pow_ui.c\"\n");
        write(&root.join("lib/pow_ui.c"), "int x;\n");
        assert_eq!(
            textual_includes(root, "lib", &strs(&["regex.c", "pow_uj.c", "pow_ui.c", "missing.c"])),
            strs(&[
                "lib/deep.c",
                "lib/pow_ui.c",
                "lib/regcomp.c",
                "lib/regex.c",
                "lib/tables.def"
            ])
        );
        assert_eq!(
            textual_includes(root, "", &strs(&["lib/regex.c"])),
            strs(&["lib/deep.c", "lib/regcomp.c", "lib/regex.c", "lib/tables.def"])
        );
    }

    #[test]
    fn test_cross_package_includes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("sub/configure.ac"), "");
        write(
            &root.join("sub/deep/a.c"),
            "#include \"../../shared.h\"\n#include \"../../top.c\"\n#include \"../own.h\"\n#include \
             \"../../../out.h\"\n#include \"../../nothere.h\"\n",
        );
        write(&root.join("shared.h"), "");
        write(&root.join("top.c"), "");
        write(&root.join("sub/own.h"), "");
        assert_eq!(cross_package_includes(root, root), strs(&["shared.h", "top.c"]));
        assert!(cross_package_includes(&root.join("sub"), root).is_empty());
    }

    #[test]
    fn test_root_textual() {
        let mut package = Package::new("", "");
        let mut notes: Vec<String> = Vec::new();
        root_textual(&mut package, &strs(&["top.c"]), &mut notes);
        assert_eq!(
            notes,
            vec!["top.c: included by other sources but no config_headers library to carry them"]
        );
        let mut config = Rule::new("cc_library", "config_headers");
        attr(&mut config, "textual_hdrs", vec!["z.c"]);
        package.after.push(Statement::Rule(config));
        root_textual(&mut package, &strs(&["top.c", "a.c"]), &mut notes);
        package.after.push(Statement::Rule(Rule::new("cc_library", "headers")));
        root_textual(&mut package, &strs(&["q.c"]), &mut notes);
        let rules = rules_by_name(&package);
        assert_eq!(
            rules["config_headers"].attrs,
            attrs(&[("textual_hdrs", AttrValue::from(vec!["a.c", "top.c", "z.c"]))])
        );
        assert_eq!(
            rules["headers"].attrs,
            attrs(&[("textual_hdrs", AttrValue::from(vec!["q.c"]))])
        );
    }

    #[test]
    fn test_generated_sources() {
        let mk = gnulibmk::parse(
            "bin_PROGRAMS = p\np_SOURCES = parse.y scan.l sub/gram.yy lex.ll\nAM_YFLAGS = -d -Wall\np_LFLAGS = \
             --nowarn-x\n",
        );
        let mut package = Package::new("", "");
        let (srcs, includes) = generated_sources(
            &mut package,
            &mk,
            "p",
            &mk.programs["p"].sources,
            "src/",
            None,
            None,
            None,
        );
        assert_eq!(
            srcs,
            strs(&[
                "src/bison/parse.c",
                "src/bison/parse.h",
                "src/flex/scan.c",
                "src/flex/scan.h",
                "src/bison/sub/gram.cc",
                "src/bison/sub/gram.hh",
                "src/flex/lex.cc",
            ])
        );
        assert_eq!(includes, strs(&["src/bison", "src/flex", "src/bison/sub"]));
        let rows = rule_rows(&package);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows[0],
            (
                "bison".to_string(),
                "src/bison/parse".to_string(),
                attrs(&[
                    ("srcs", AttrValue::from(vec!["src/parse.y"])),
                    ("outs", AttrValue::from(vec!["src/bison/parse.c", "src/bison/parse.h"])),
                    (
                        "args",
                        AttrValue::from(vec![
                            "-o",
                            "$(execpath src/bison/parse.c)",
                            "--defines=$(execpath src/bison/parse.h)",
                            "-Wnone",
                            "-Wall",
                            "$(execpath src/parse.y)",
                        ])
                    ),
                ]),
                strs(&["src/Makefile.am: parse.y, run through bison at build time."]),
                Some("@bison//:bison.bzl".to_string()),
            )
        );
        assert_eq!(
            rows[1].2["args"],
            AttrValue::from(vec![
                "-o",
                "$(execpath src/flex/scan.c)",
                "--header-file=$(execpath src/flex/scan.h)",
                "--nowarn",
                "--nowarn-x",
                "$(execpath src/scan.l)",
            ])
        );
        assert_eq!(rows[2].1, "src/bison/sub/gram");
        assert_eq!(
            rows[2].2["outs"],
            AttrValue::from(vec!["src/bison/sub/gram.cc", "src/bison/sub/gram.hh"])
        );
        assert_eq!(rows[3].2["outs"], AttrValue::from(vec!["src/flex/lex.cc"]));
        assert_eq!(
            rows[3].2["args"],
            AttrValue::from(vec![
                "-o",
                "$(execpath src/flex/lex.cc)",
                "--c++",
                "--nowarn",
                "--nowarn-x",
                "$(execpath src/lex.ll)",
            ])
        );
        assert_eq!(rows[3].4.as_deref(), Some("@flex//:flex.bzl"));
    }

    #[test]
    fn test_generated_sources_template_and_self_module() {
        let mut mk = gnulibmk::parse(
            "bin_PROGRAMS = p\np_SOURCES = grammar.y\ngrammar.y: grammar.y.in\n\t$(SHELL) ./config.status $@\n",
        );
        mk.subst_templates
            .insert("grammar.y".to_string(), "grammar.y.in".to_string());
        let mut package = Package::new("", "");
        assert_eq!(
            generated_sources(&mut package, &mk, "p", &mk.programs["p"].sources, "", None, None, None),
            (strs(&["bison/grammar.c", "bison/grammar.h"]), strs(&["bison"]))
        );
        let rows = rule_rows(&package);
        assert_eq!(
            rows[0],
            (
                "autoconf_hdr".to_string(),
                "grammar_y".to_string(),
                attrs(&[
                    ("out", AttrValue::from("grammar.y")),
                    ("mode", AttrValue::from("subst")),
                    ("template", AttrValue::from("grammar.y.in")),
                    ("deps", AttrValue::from(vec![":autoconf"])),
                ]),
                strs(&["Makefile.in: grammar.y as config.status writes it from grammar.y.in."]),
                Some("//autoconf:autoconf_hdr.bzl".to_string()),
            )
        );
        assert_eq!(rows[1].1, "bison/grammar");
        assert_eq!(rows[1].2["srcs"], AttrValue::from(vec![":grammar_y"]));
        assert_eq!(
            rows[1].2["args"],
            AttrValue::from(vec![
                "-o",
                "$(execpath bison/grammar.c)",
                "--defines=$(execpath bison/grammar.h)",
                "-Wnone",
                "$(execpath :grammar_y)",
            ])
        );

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("src/parse-gram.c"), "");
        let mut state = new_state();
        state.tarname = "bison".to_string();
        let mk = gnulibmk::parse("bin_PROGRAMS = p\np_SOURCES = parse-gram.y\n");
        let mut package = Package::new("", "");
        let mut notes: Vec<String> = Vec::new();
        assert_eq!(
            generated_sources(
                &mut package,
                &mk,
                "p",
                &mk.programs["p"].sources,
                "src/",
                Some(root),
                Some(&mut state),
                Some(&mut notes)
            ),
            (strs(&["src/parse-gram.c"]), Vec::new())
        );
        assert_eq!(
            notes,
            vec![
                "src/Makefile.am: parse-gram.y: this module is bison itself; the shipped parse-gram.c is compiled \
                 instead of running the tool"
            ]
        );
        assert!(package.after.is_empty());
    }

    #[test]
    fn test_generated_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("lib/regex.c"), "");
        write(&root.join("colorize-posix.c"), "");
        let mk = gnulibmk::parse(
            "noinst_LIBRARIES = libver.a\nnodist_libver_a_SOURCES = version.c version.h other.c plain.c lib/regex.c \
             gone.c\nversion.c: Makefile\n\tprintf '#include \"version.h\"\\n' > $@t\n\tprintf 'char const *v = \
             \"$(PACKAGE_VERSION)\";\\n' >> $@t\n\tmv $@t $@\nplain.c: Makefile\n\techo '#include \
             <colorize-posix.c>' > $@\nother.c: Makefile\n\tsed 's/x/y/' < $< > $@\n",
        );
        let sources = mk.libraries.values().next().unwrap().sources.clone();
        let mut package = Package::new("", "");
        let mut state = new_state();
        let mut notes: Vec<String> = Vec::new();
        let mut decisions = from_text(
            "DECISIONS = {\"generated:version.h\": IGNORE, \"generated:other.c\": \":hand\", \"generated:gone.c\": \
             decision(rule = \"genrule(name = \\\"g\\\")\", loads = [\"load(\\\"x\\\", \\\"genrule\\\")\"])}",
        );
        let (out, excluded) = generated_files(
            &mut package,
            &mk,
            "",
            &sources,
            root,
            &mut notes,
            &mut decisions,
            "libver.a",
            Some(&mut state),
        )
        .unwrap();
        assert_eq!(out, strs(&["version.c", "other.c", "plain.c", "gone.c"]));
        assert_eq!(excluded, strs(&["version.h"]));
        assert_eq!(
            notes,
            vec![
                "Makefile.am: version.h left out (generated decision missing or IGNORE)",
                "Makefile.am: other.c is expected from :hand, which the hand-written BUILD file does not define",
            ]
        );
        let rows = rule_rows(&package);
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            (
                "write_file".to_string(),
                "version_c_in".to_string(),
                attrs(&[
                    ("out", AttrValue::from("version.c.in")),
                    (
                        "content",
                        AttrValue::from(vec!["#include \"version.h\"", "char const *v = @PACKAGE_VERSION@;", ""])
                    ),
                    ("newline", AttrValue::from("unix")),
                ]),
                strs(&[
                    "Makefile.am: version.c, written by its recipe; configure's values come from the autoconf results \
                     (@PACKAGE_VERSION@ is the quoted C literal)."
                ]),
                Some("@bazel_skylib//rules:write_file.bzl".to_string()),
            )
        );
        assert_eq!(
            rows[1],
            (
                "autoconf_hdr".to_string(),
                "version_c".to_string(),
                attrs(&[
                    ("out", AttrValue::from("version.c")),
                    ("mode", AttrValue::from("subst")),
                    ("template", AttrValue::from("version.c.in")),
                    ("deps", AttrValue::from(vec![":autoconf"])),
                ]),
                Vec::new(),
                Some("//autoconf:autoconf_hdr.bzl".to_string()),
            )
        );
        assert_eq!(
            rows[2],
            (
                "write_file".to_string(),
                "plain_c".to_string(),
                attrs(&[
                    ("out", AttrValue::from("plain.c")),
                    ("content", AttrValue::from(vec!["#include <colorize-posix.c>", ""])),
                    ("newline", AttrValue::from("unix")),
                ]),
                strs(&["Makefile.am: plain.c, written by its recipe."]),
                Some("@bazel_skylib//rules:write_file.bzl".to_string()),
            )
        );
        assert!(matches!(&package.after[3], Statement::Raw(_)));
        assert_eq!(package.after.len(), 4);
        assert_eq!(
            state.generated_includes,
            ["colorize-posix.c"]
                .into_iter()
                .map(str::to_string)
                .collect::<IndexSet<String>>()
        );
        assert!(decisions.pending.is_empty());

        // Already declared by a raw rule, or a gnulib wrapper header: nothing to write.
        let mut package = Package::new("", "");
        package
            .after
            .push(Statement::Raw(Raw::new("genrule(outs = [\"x.c\"])")));
        let mut state = new_state();
        state.generated_headers.insert("wrap.h".to_string());
        let mk = gnulibmk::parse("noinst_LIBRARIES = l.a\nl_a_SOURCES = x.c wrap.h\n");
        let sources = mk.libraries.values().next().unwrap().sources.clone();
        assert_eq!(
            generated_files(
                &mut package,
                &mk,
                "",
                &sources,
                root,
                &mut Vec::new(),
                &mut Decisions::default(),
                "l.a",
                Some(&mut state)
            )
            .unwrap(),
            (strs(&["x.c"]), Vec::new())
        );
        assert_eq!(package.after.len(), 1);
    }

    /// BIND's `code.h`, which gen writes to include the rdata/ tree: a library of the hand-written
    /// BUILD file provides it with the files it includes, and the consumer depends on that.
    #[test]
    fn test_generated_file_from_a_library() {
        let dir = tempfile::tempdir().unwrap();
        let mk = gnulibmk::parse("noinst_LIBRARIES = l.a\nl_a_SOURCES = code.h\n");
        let sources = mk.libraries.values().next().unwrap().sources.clone();
        let text = "DECISIONS = {\"generated:code.h\": decision.attrs(deps = [\":tables\"])}";
        let mut state = new_state();
        let run = |state: &mut ProjectState, notes: &mut Vec<String>| {
            generated_files(
                &mut Package::new("", ""),
                &mk,
                "",
                &sources,
                dir.path(),
                notes,
                &mut from_text(text),
                "l.a",
                Some(state),
            )
        };
        let error = run(&mut state, &mut Vec::new()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(":tables is not a rule of the hand-written BUILD file")
        );
        state
            .hand_targets
            .insert("tables".to_string(), "cc_library".to_string());
        let mut notes: Vec<String> = Vec::new();
        assert_eq!(run(&mut state, &mut notes).unwrap(), (Vec::new(), strs(&["code.h"])));
        assert_eq!(notes, ["Makefile.am: code.h comes from :tables (generated decision)"]);
        assert_eq!(state.generated_deps["code.h"], strs(&[":tables"]));
        // Only `deps` provide a file.
        assert!(
            Decisions::from_text(
                "DECISIONS = {\"generated:code.h\": decision.attrs(copts = [\"-DX\"])}",
                "<decisions>"
            )
            .and_then(|mut decisions| {
                decisions.resolve(&dec::Request::new(
                    "generated:code.h".to_string(),
                    "generated",
                    String::new(),
                    String::new(),
                ))
            })
            .is_err()
        );
    }

    #[test]
    fn test_am_condition_and_arms() {
        let mut state = new_state();
        state
            .am_conditionals
            .insert("WINDOWSENV".to_string(), Cond::host_os(&["mingw32"]));
        state.am_conditionals.insert("X".to_string(), Cond::truthy("x"));
        assert_eq!(am_condition("!X", &state), Some(df::neg(Cond::truthy("x"))));
        assert_eq!(
            am_condition("WINDOWSENV && X", &state),
            Some(df::conj([Cond::host_os(&["mingw32"]), Cond::truthy("x")]))
        );
        assert_eq!(am_condition("Y", &state), None);
        assert_eq!(
            conditional_arm("WINDOWSENV", &mut state).as_deref(),
            Some("@platforms//os:windows")
        );
        assert_eq!(
            conditional_arm("!WINDOWSENV", &mut state).as_deref(),
            Some("!@platforms//os:windows")
        );
        assert_eq!(conditional_arm("X", &mut state), None);
    }

    #[test]
    fn test_path_helpers() {
        assert_eq!(normpath("a/./b/../c"), "a/c");
        assert_eq!(normpath("../x"), "../x");
        assert_eq!(normpath(""), ".");
        assert_eq!(join_path("", "x.c"), "x.c");
        assert_eq!(join_path("a", "/x.c"), "/x.c");
        assert_eq!(join_path("a/", "x.c"), "a/x.c");
        assert_eq!(dirname("a/b.c"), "a");
        assert_eq!(dirname("b.c"), "");
        assert_eq!(dirname("/b.c"), "/");
        assert_eq!(dirname("a//b.c"), "a");
    }
}
