//! The gnulib library of a project: `gnulib.mk` and `gnulib-comp.m4` as one cc_library with
//! its wrapper headers, conditional sources and module indicators.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use indexmap::{IndexMap, IndexSet};
use regex::{Captures, Regex};

use crate::autotools::posix;
use crate::common::{
    GNULIB_GENERATED_DIR, KNOWN_EXTRA_PLATFORMS, NO_WARNINGS, SOURCE_SUFFIXES, config_deps, dict_literal,
    dict_of_lists, gnulib_modules, header_patterns, list_literal, platform_labels,
};
use crate::dataflow::{self as df, Cond};
use crate::decisions::{self as dec, DecisionError, Decisions};
use crate::emit::label_sort_key;
use crate::expand::Expansion;
use crate::gnulibmk;
use crate::index::PortIndex;
use crate::ir::{Assign, AttrValue, Call, CheckItem, Package, Raw, Rule, Statement, Target};
use crate::lower;
use crate::makefiles::{am_block, library_target, program_names};
use crate::results::port_provided;
use crate::sedtext;
use crate::sources::{
    am_condition, built_sources, generated_files, sed_rewrites, simplified_conditions, textual_includes,
};
use crate::translate::{GnulibLibrary, ProjectState, basename, condition_names, describe, slug};

/// The snippet files gnulib's `make` splices into generated headers, keyed by the marker comment
/// each replaces.
pub static GL_INLINES: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        (
            "/* The definition of _GL_ARG_NONNULL is copied here.  */",
            "arg-nonnull.h",
        ),
        (
            "/* The definition of _GL_WARN_ON_USE is copied here.  */",
            "warn-on-use.h",
        ),
        ("/* The definition of _Noreturn is copied here.  */", "_Noreturn.h"),
        (
            "/* The definitions of _GL_FUNCDECL_RPL etc. are copied here.  */",
            "c++defs.h",
        ),
    ])
});

/// Where a gnulib fragment usually lives when no gnulib-comp.m4 says.
pub const GNULIB_MK_CANDIDATES: [&str; 5] = [
    "lib/gnulib.mk",
    "gl/gnulib.mk",
    "gnulib/gnulib.mk",
    "lib/Makefile.am",
    "gl/Makefile.am",
];

/// gl_CONDITIONAL tests over variables gl_INIT computes outside the ports' macros, spelled as the
/// hand overlays spell them.
pub const KNOWN_SRC_CONDITIONS: [(&str, &str); 1] = [("GL_COND_OBJ_STDIO_CONSOLESAFE", "USES_MSVCRT==1")];

/// Automake conditionals of known macros: `gl_LIBUNISTRING_VERSION_CMP` compiles the bundled
/// libunistring source unless a system libunistring of a sufficient version was found.
pub const KNOWN_AM_CONDITIONS: [(&str, &str); 1] = [("gl_LIBUNISTRING_VERSION_CMP", "HAVE_LIBUNISTRING!=yes")];

/// `condition_table`'s value for a condition decided ALWAYS (its sources are plain); it never
/// reaches the generated SRC_CONDITIONS table.
pub const ALWAYS_CONDITION: &str = "1";
/// `condition_table`'s value for a condition decided NEVER (its sources are left out, with a
/// note); it never reaches the generated SRC_CONDITIONS table.
pub const NEVER_CONDITION: &str = "0";

/// `include gnulib.mk` / `include Makefile.gnulib` in the Makefile.am that fills the library.
static INCLUDE_GNULIB_MK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^include\s+\S*(?:gnulib\.mk|Makefile\.gnulib)\s*$").expect("a valid pattern"));
/// gnulib-comp.m4 says where gnulib-tool put the library ...
static GL_SOURCE_BASE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*gl_source_base='([^']*)'").expect("a valid pattern"));
/// ... and what it named the fragment.
static GL_MAKEFILE_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"--makefile-name=(\S+)").expect("a valid pattern"));
/// One character that is not a letter or a digit (`re.sub(r"[^A-Za-z0-9]", "_", ...)`).
static NON_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9]").expect("a valid pattern"));
/// The archive suffix of a library's file name: `libgnu.a`, libtool's `libgnu.la`.
static ARCHIVE_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.l?a$").expect("a valid pattern"));

/// `Path.read_text(encoding="utf-8", errors="replace")`: the file's text with undecodable bytes
/// replaced and universal newlines applied.
fn read_text(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

/// `path.name`: the last component of a path as text, "" when it has none.
fn path_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `src / prefix / name`: `prefix` is empty or ends with a slash.
fn under(src: &Path, prefix: &str, name: &str) -> PathBuf {
    src.join(format!("{prefix}{name}"))
}

/// `text[len(prefix):]`: the text after as many characters as `prefix` has.
fn after_prefix<'a>(text: &'a str, prefix: &str) -> &'a str {
    match text.char_indices().nth(prefix.chars().count()) {
        Some((at, _)) => &text[at..],
        None => "",
    }
}

/// `text[:-n]`: the text without its last `n` characters.
fn drop_last(text: &str, n: usize) -> String {
    let keep = text.chars().count().saturating_sub(n);
    text.chars().take(keep).collect()
}

/// An optional text as a Python f-string spells it: the text, or `None`.
fn opt_str(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("None")
}

/// Python's `str.splitlines()`: every line break character, `\r\n` as one, no trailing empty
/// line.
fn py_splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let is_break = matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        out.push(&text[start..at]);
        let mut end = at + c.len_utf8();
        if c == '\r' && text[end..].starts_with('\n') {
            chars.next();
            end += 1;
        }
        start = end;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// A Starlark dict of string literals from string pairs.
fn str_dict<'a, I>(items: I) -> AttrValue
where
    I: IntoIterator<Item = (&'a String, &'a String)>,
{
    AttrValue::Dict(
        items
            .into_iter()
            .map(|(key, value)| (key.clone(), AttrValue::Str(value.clone())))
            .collect(),
    )
}

/// An `Assign` with its comments.
fn assign(name: impl Into<String>, value: impl Into<AttrValue>, comments: &[&str]) -> Statement {
    let mut statement = Assign::new(name, value);
    statement.comments = comments.iter().map(|c| c.to_string()).collect();
    Statement::Assign(statement)
}

/// A `Rule` with its attributes, comments and load.
fn rule(
    kind: &str,
    name: impl Into<String>,
    attrs: IndexMap<String, AttrValue>,
    comments: &[String],
    load_from: Option<&str>,
) -> Rule {
    let mut rule = Rule::new(kind, name);
    rule.attrs = attrs;
    rule.comments = comments.to_vec();
    rule.load_from = load_from.map(|l| l.to_string());
    rule
}

/// `attrs[key] = value`.
fn attr(attrs: &mut IndexMap<String, AttrValue>, key: &str, value: impl Into<AttrValue>) {
    attrs.insert(key.to_string(), value.into());
}

/// The gnulib fragment makefiles of the tree: where each gnulib-comp.m4 says its library lives
/// (libpaper's `m4/gnulib-comp.m4` with `gl_source_base='libgnu'` and `src/m4/gnulib-comp.m4` with
/// `src/libgnu`, both `--makefile-name=Makefile.gnulib`), else `lib/gnulib.mk` and the other usual
/// places.  One library per directory; the first is the primary.
pub fn gnulib_mk_paths(src: &Path, expansion: &Expansion) -> io::Result<Vec<PathBuf>> {
    let mut found: Vec<PathBuf> = Vec::new();
    for relative in &expansion.m4_files {
        let path = expansion.work_dir.join(relative);
        if basename(relative) != "gnulib-comp.m4" || !path.is_file() {
            continue;
        }
        let text = read_text(&path)?;
        let Some(base) = GL_SOURCE_BASE_RE.captures(&text) else {
            continue;
        };
        let mut names: Vec<&str> = GL_MAKEFILE_NAME_RE
            .captures(&text)
            .map(|named| vec![named.get(1).map_or("", |m| m.as_str())])
            .unwrap_or_default();
        names.extend(["gnulib.mk", "Makefile.gnulib", "Makefile.am"]);
        let hit = names
            .iter()
            .map(|n| src.join(format!("{}/{n}", &base[1])))
            .find(|candidate| candidate.is_file());
        if let Some(hit) = hit
            && !found.iter().any(|f| f.parent() == hit.parent())
        {
            found.push(hit);
        }
    }
    if found.is_empty()
        && let Some(hit) = GNULIB_MK_CANDIDATES.iter().map(|c| src.join(c)).find(|c| c.is_file())
    {
        found.push(hit);
    }
    Ok(found)
}

/// `-e 's|@''GUARD_PREFIX''@|GL|g'`: a wrapper-header substitution gnulib.mk spells as a literal
/// rather than a configure variable.
static LITERAL_SED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"s\|@''([A-Z][A-Z0-9_]*)''@\|([A-Za-z0-9_./-]*)\|g").expect("a valid pattern"));

/// `#include "x.h"` at the start of a line.
pub static QUOTED_INCLUDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^\s*#\s*include\s+"([^"]+)""#).expect("a valid pattern"));
/// A gnulib result variable by its prefix.
pub static GNULIB_VARIABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:REPLACE|HAVE|GNULIB|GL_GENERATE|NEED|WANT)_[A-Z0-9_]+$").expect("a valid pattern")
});
/// `@GNULIB_X@`, and stdbit.in.h's `@GL_STDC_X@` (indicators that do not go through
/// gl_MODULE_INDICATOR_INIT_VARIABLE, since the header does not #include_next).
static TEMPLATE_INDICATOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@((?:GNULIB|GL_STDC)_[A-Z0-9_]+)@").expect("a valid pattern"));
/// `@HAVE_X@` / `@REPLACE_X@`.
static TEMPLATE_VARIABLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@((?:HAVE|REPLACE)_[A-Z0-9_]+)@").expect("a valid pattern"));
/// Any `@NAME@`.
static TEMPLATE_PLACEHOLDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@([A-Z][A-Z0-9_]*)@").expect("a valid pattern"));

/// The @GNULIB_X@ module indicators the wrapper-header templates read.
pub fn template_indicators(templates: &[PathBuf]) -> io::Result<BTreeSet<String>> {
    template_names(templates, &TEMPLATE_INDICATOR_RE)
}

/// The @HAVE_X@ / @REPLACE_X@ variables the wrapper-header templates read.
pub fn template_variables(templates: &[PathBuf]) -> io::Result<BTreeSet<String>> {
    template_names(templates, &TEMPLATE_VARIABLE_RE)
}

/// Every @NAME@ the wrapper-header templates read.
pub fn template_placeholders(templates: &[PathBuf]) -> io::Result<BTreeSet<String>> {
    template_names(templates, &TEMPLATE_PLACEHOLDER_RE)
}

/// The names `pattern`'s group captures across the templates that exist.
fn template_names(templates: &[PathBuf], pattern: &Regex) -> io::Result<BTreeSet<String>> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for template in templates {
        if template.is_file() {
            let text = read_text(template)?;
            out.extend(pattern.captures_iter(&text).map(|c| c[1].to_string()));
        }
    }
    Ok(out)
}

/// The literal wrapper-header substitutions of a gnulib.mk (`GUARD_PREFIX` -> `GL`), the first
/// value of each name.
pub fn literal_sed_substs(mk_text: &str) -> IndexMap<String, String> {
    let mut out: IndexMap<String, String> = IndexMap::new();
    for captures in LITERAL_SED_RE.captures_iter(mk_text) {
        let (name, value) = (&captures[1], &captures[2]);
        if !value.starts_with('$') {
            out.entry(name.to_string()).or_insert_with(|| value.to_string());
        }
    }
    out
}

/// `GL_GENERATE_<HDR>_H` for the gl_CONDITIONAL_HEADER calls of gl_INIT's own code (the module's
/// inline code sets it from the header check), unless a port among the dependencies provides it
/// already (sigsegv).
pub fn header_variables(
    main: &mut Target,
    state: &ProjectState,
    index: Option<&PortIndex>,
    extra_labels: &[String],
) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    let ported = port_provided(&[&*main], index, extra_labels).variables;
    let mut items: Vec<(&String, &Cond)> = state.header_conditions.iter().collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    for (var, cond) in items {
        if ported.contains_key(var) {
            continue;
        }
        let lowered = lower_gnulib(cond, state);
        let expressible = lowered.ok()
            && lowered
                .expr
                .as_ref()
                .is_some_and(|expr| !condition_names(expr).contains(var));
        if !expressible {
            // bison's textstyle.h: generated when libtextstyle is not found, which it
            // is not (no registry module); the stub header is the portable answer.
            let why = lowered
                .unknown
                .clone()
                .filter(|unknown| !unknown.is_empty())
                .unwrap_or_else(|| describe(cond));
            let mut call = Call::new("checks.M4_VARIABLE").arg(var.as_str()).arg("true");
            call.comments = vec![format!(
                "gl_CONDITIONAL_HEADER: {var}; its condition ({why}) cannot be expressed, so the header is \
                 generated (the optional library is absent)."
            )];
            main.checks.push(CheckItem::Call(call));
            notes.push(format!(
                "{var}: gl_CONDITIONAL_HEADER's condition cannot be expressed ({why}); set to true (the header is \
                 generated)"
            ));
            continue;
        }
        let expr = lowered.expr.clone().unwrap_or_default();
        let mut call = Call::new("checks.M4_VARIABLE")
            .arg(var.as_str())
            .kwarg("condition", expr)
            .kwarg("if_true", "true")
            .kwarg("if_false", "false");
        call.comments = vec![format!(
            "gl_CONDITIONAL_HEADER: {var} from gl_INIT's inline module code."
        )];
        main.checks.push(CheckItem::Call(call));
    }
    notes
}

/// `$ERRNO_H`, `$STDINT_H`: gnulib's header variables, non-empty exactly when
/// gl_CONDITIONAL_HEADER sets GL_GENERATE_<HDR>_H (what the ports provide).
static HEADER_VAR_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"^(?!HAVE_|REPLACE_|GNULIB_|GL_|NEXT_)[A-Z][A-Z0-9_]*_H$").expect("a valid pattern")
});

/// Spell a gnulib.mk condition the way the ports' results are named: a variable that is both a
/// subst and a define of a port by its subst result (`ac_cv_subst_HAVE_X`: the rules reject the
/// ambiguous bare name), and a header variable (`test -n "$ERRNO_H"`) by `GL_GENERATE_ERRNO_H`.
pub(crate) fn gnulib_names(state: &ProjectState) -> Box<dyn Fn(&Cond) -> Cond + '_> {
    Box::new(move |cond: &Cond| df::map_atoms(cond, &|atom| gnulib_atom(atom, state)))
}

/// One atom of `gnulib_names`: a Truthy, Eq or Glob respelled; anything else as it is.
fn gnulib_atom(atom: &Cond, state: &ProjectState) -> Cond {
    let name = match atom {
        Cond::Truthy { name } | Cond::Eq { name, .. } | Cond::Glob { name, .. } => name,
        other => return other.clone(),
    };
    if HEADER_VAR_RE.is_match(name).unwrap_or(false) {
        let generated = Cond::eq(&format!("GL_GENERATE_{name}"), "true");
        return match atom {
            Cond::Truthy { .. } => generated,
            Cond::Eq { value, .. } => {
                if value.is_empty() {
                    df::neg(generated)
                } else {
                    generated
                }
            }
            _ => atom.clone(),
        };
    }
    let probe = probe_of(name, state);
    if let (Some(probe), Cond::Eq { value, .. }) = (&probe, atom)
        && (value == "0" || value == "1")
    {
        // `test $HAVE_WCWIDTH = 0`: the probe's failure.  The bare name would find the
        // header port's default (`HAVE_WCWIDTH=1` in wchar_h's) where the failed probe
        // defined nothing, and `ac_cv_subst_HAVE_X` names that default outright.
        return if value == "1" {
            Cond::truthy(probe)
        } else {
            df::neg(Cond::truthy(probe))
        };
    }
    if state.port_ambiguous.contains(name) {
        let name = format!("ac_cv_subst_{name}");
        return match atom {
            Cond::Truthy { .. } => Cond::truthy(&name),
            Cond::Eq { value, .. } => Cond::eq(&name, value),
            Cond::Glob { pattern, .. } => Cond::glob(&name, pattern),
            other => other.clone(),
        };
    }
    atom.clone()
}

/// A gnulib.mk condition lowered to the rules' expression language, its atoms respelled as the
/// ports name their results (`gnulib_names`).
pub(crate) fn lower_gnulib(cond: &Cond, state: &ProjectState) -> lower::Lowered {
    lower::expression(&gnulib_names(state)(cond))
}

/// The cache variable of the port probe that alone produces HAVE_* `name`, for a name only a
/// define and a header default carry (wcwidth's); None where a port substitutes the name as a
/// result (the probe's `subst =`, an `AC_SUBST`, a platform arm's constant) or holds it as an
/// M4 variable: that result exists on every platform, where the probe may not run.
pub fn probe_of(name: &str, state: &ProjectState) -> Option<String> {
    if state.port_result_substs.contains(name)
        || state.port_plain_substs.contains(name)
        || state.port_variables.contains(name)
    {
        return None;
    }
    state.port_probes.get(name).cloned()
}

/// gnulib.mk rules that write a header with echo lines (libgmp-mpz's `lib/gmp.h`: `#include
/// "mini-gmp.h"` under `if GL_GENERATE_GMP_H` + `if GL_GENERATE_MINI_GMP_H`, `#include <gmp/gmp.h>`
/// under `if GL_GENERATE_GMP_GMP_H`): one template per header, written next to the BUILD file,
/// the variants chosen by `#if` on the substituted true/false of their own conditionals, the
/// header itself generated under the conditional the variants share, like the `.in.h` wrappers.
pub(crate) fn echo_wrapper_headers(
    mk: &gnulibmk::Makefile,
    prefix: &str,
    state: &mut ProjectState,
    notes: &mut Vec<String>,
) -> Vec<gnulibmk::GeneratedHeader> {
    let mut by_out: IndexMap<&str, Vec<&gnulibmk::EchoHeader>> = IndexMap::new();
    for header in &mk.echo_headers {
        by_out.entry(header.out.as_str()).or_default().push(header);
    }
    let mut out: Vec<gnulibmk::GeneratedHeader> = Vec::new();
    let mut paths: Vec<&str> = by_out.keys().copied().collect();
    paths.sort();
    for path in paths {
        let variants = &by_out[path];
        let rel = if !prefix.is_empty() && path.starts_with(prefix) {
            after_prefix(path, prefix)
        } else {
            path
        };
        let conditions: Vec<&str> = variants.iter().filter_map(|h| h.condition.as_deref()).collect();
        if conditions.len() != variants.len() {
            notes.push(format!(
                "{path}: written by an unconditional echo recipe; not generated"
            ));
            continue;
        }
        let conjuncts: Vec<Vec<&str>> = conditions.iter().map(|c| c.split(" && ").collect()).collect();
        let common: Vec<&str> = conjuncts
            .first()
            .map(|first| {
                first
                    .iter()
                    .copied()
                    .filter(|c| conjuncts[1..].iter().all(|cs| cs.contains(c)))
                    .collect()
            })
            .unwrap_or_default();
        if common.len() != 1 || !common[0].starts_with("GL_GENERATE_") {
            notes.push(format!(
                "{path}: echo-written header whose rules share no single GL_GENERATE_* conditional ({}); not \
                 generated",
                conditions.join("; ")
            ));
            continue;
        }
        let shared = common[0];
        let mut lines: Vec<String> = vec![
            format!("/* {rel}, as {prefix}gnulib.mk writes it: generated under {shared}, the variant chosen"),
            "   by the conditionals each rule is under (substituted as the words true / false). */".to_string(),
            "#define _gl_echo_true 1".to_string(),
            "#define _gl_echo_false 0".to_string(),
        ];
        for (header, condition) in variants.iter().zip(&conditions) {
            let residual: Vec<&str> = condition.split(" && ").filter(|c| *c != shared).collect();
            if !residual.is_empty() {
                let guards: Vec<String> = residual.iter().map(|c| format!("_gl_echo_@{c}@")).collect();
                lines.push(format!("#if {}", guards.join(" && ")));
            }
            lines.extend(header.lines.iter().cloned());
            if !residual.is_empty() {
                lines.push("#endif".to_string());
            }
        }
        lines.extend(["#undef _gl_echo_true", "#undef _gl_echo_false", ""].map(str::to_string));
        let stem = gnulibmk::header_stem(rel);
        let template = format!("_echo/{stem}.in.h");
        state
            .extra_templates
            .insert(format!("{prefix}{template}"), lines.join("\n"));
        out.push(gnulibmk::GeneratedHeader {
            out: rel.to_string(),
            template: template.clone(),
            condition: Some(shared.to_string()),
            extra_inputs: Vec::new(),
            module: variants[0].module.clone(),
        });
        notes.push(format!(
            "{path}: written by echo recipes in {prefix}gnulib.mk; rendered as the template {prefix}{template}"
        ));
    }
    out
}

/// The top-level names two gnulib libraries of one BUILD file would both define.
static SHARED_NAMES_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(GL_INLINES|GL_SUBSTITUTIONS|GNULIB_COND_HDR_[A-Z]+|SRC_CONDITIONS)\b").expect("a valid pattern")
});

/// A second gnulib library's top-level names (`SRC_CONDITIONS`, `GNULIB_COND_HDR_STEMS`, ...) carry
/// the library's prefix, so the two do not collide in the BUILD file.
pub(crate) fn prefix_shared_names(items: &mut [Statement], prefix: &str) {
    let sub = |text: &str| -> String {
        SHARED_NAMES_RE
            .replace_all(text, |caps: &Captures| format!("{prefix}{}", &caps[1]))
            .into_owned()
    };
    /// An attribute value with the shared names prefixed in its Raw texts, lists and dicts through.
    fn rewrite(value: &AttrValue, sub: &dyn Fn(&str) -> String) -> AttrValue {
        match value {
            AttrValue::Raw(raw) => AttrValue::Raw(Raw::new(sub(&raw.text))),
            AttrValue::List(items) => AttrValue::List(items.iter().map(|v| rewrite(v, sub)).collect()),
            AttrValue::Dict(items) => {
                AttrValue::Dict(items.iter().map(|(k, v)| (k.clone(), rewrite(v, sub))).collect())
            }
            other => other.clone(),
        }
    }
    for item in items.iter_mut() {
        match item {
            Statement::Assign(assign) => {
                assign.name = sub(&assign.name);
                assign.value = rewrite(&assign.value, &sub);
            }
            Statement::Raw(raw) => raw.text = sub(&raw.text),
            Statement::Rule(rule) => {
                rule.attrs = rule.attrs.iter().map(|(k, v)| (k.clone(), rewrite(v, &sub))).collect();
            }
            Statement::Target(_) | Statement::Each(_) => {}
        }
    }
}

/// The gnulib library of `lib/gnulib.mk` (together with the Makefile.am that includes it): the
/// generated and conditional wrapper headers (`autoconf_hdr`, `cc_gnulib_conditional_hdrs`), the
/// private headers library, `autoconf_srcs` for the sources under gnulib's conditionals (host-OS
/// ones as a platform `select()`), and the `cc_library` itself, named per `library_target`.
/// Records the library on `state` for the programs that link it; a second library's shared names
/// are prefixed with its own (`GNUPAPER_SRC_CONDITIONS`).
pub fn gnulib_library(
    package: &mut Package,
    mk_path: &Path,
    src: &Path,
    state: &mut ProjectState,
    config_targets: &[String],
    notes: &mut Vec<String>,
    decisions: &mut Decisions,
) -> Result<Option<GnulibLibrary>, DecisionError> {
    let start = package.after.len();
    let Some(library) = emit_gnulib_library(package, mk_path, src, state, config_targets, notes, decisions)? else {
        return Ok(None);
    };
    if !state.gnulib_libraries.is_empty() {
        let tail = library.label.rsplit('/').next().unwrap_or("").trim_start_matches(':');
        let upper = NON_ALNUM_RE.replace_all(tail, "_").to_uppercase();
        prefix_shared_names(&mut package.after[start..], &format!("{upper}_"));
    }
    state.gnulib_libraries.push(library.clone());
    Ok(Some(library))
}

/// The conditions, platforms and exceptions `condition_table` computes.
type ConditionTable = (
    IndexMap<String, String>,
    IndexMap<String, Vec<String>>,
    IndexMap<String, Vec<String>>,
);

/// What `classify_sources` sorts the library's sources into.
type ClassifiedSources = (
    IndexMap<String, String>,
    IndexMap<String, Vec<String>>,
    Vec<(String, Vec<String>)>,
    Vec<(String, gnulibmk::Source, String)>,
    Vec<String>,
);

/// `gnulib_library` without the recording on `state`: the statements appended to `package.after`
/// and the library, None (with a note) when the fragment declares no library with sources.
pub(crate) fn emit_gnulib_library(
    package: &mut Package,
    mk_path: &Path,
    src: &Path,
    state: &mut ProjectState,
    _config_targets: &[String],
    notes: &mut Vec<String>,
    decisions: &mut Decisions,
) -> Result<Option<GnulibLibrary>, DecisionError> {
    let parent = mk_path.parent().unwrap_or_else(|| Path::new(""));
    let lib_dir = match parent.strip_prefix(src) {
        Ok(relative) => posix(relative),
        Err(_) => {
            // Python's `Path.relative_to` raises ValueError here.
            return Err(DecisionError::Malformed(format!(
                "'{}' is not in the subpath of '{}'",
                parent.display(),
                src.display()
            )));
        }
    };
    let mk_name = path_name(mk_path);
    let mk_text = read_text(mk_path)?;
    // gnulib.mk is a fragment: the library it fills (`noinst_LIBRARIES = libfoo.a`)
    // is declared by the Makefile.am that includes it.
    let mut parse_text = mk_text.clone();
    // ... or by the lib/local.mk a non-recursive top Makefile.am includes (bison's
    // adds lib/path-join.c to the library gnulib.mk fills).
    let sibling = ["Makefile.am", "local.mk"]
        .iter()
        .map(|name| parent.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| parent.join("Makefile.am"));
    if mk_name != "Makefile.am" && sibling.is_file() {
        let am_text = read_text(&sibling)?;
        parse_text = if INCLUDE_GNULIB_MK_RE.is_match(&am_text) {
            INCLUDE_GNULIB_MK_RE
                .replacen(&am_text, 1, |_: &Captures| mk_text.clone())
                .into_owned()
        } else {
            format!("{am_text}\n{mk_text}")
        };
    }
    let mut mk = gnulibmk::parse(&parse_text);
    notes.extend(mk.notes.iter().map(|n| format!("{mk_name}: {n}")));
    let prefix = if lib_dir.is_empty() || lib_dir == "." {
        String::new()
    } else {
        format!("{lib_dir}/")
    };
    if !prefix.is_empty() && gnulibmk::strip_directory(&mut mk, &lib_dir) {
        notes.push(format!(
            "{mk_name}: paths carry `{lib_dir}/` (a non-recursive Makefile.am); the directory is stripped and added \
             back once"
        ));
    }
    let libraries: Vec<&gnulibmk::Library> = mk
        .libraries
        .values()
        .filter(|l| !l.sources.is_empty() || !l.libadd.is_empty())
        .collect();
    let Some(first) = libraries.first() else {
        notes.push(format!("{}: no library with sources", mk_path.display()));
        return Ok(None);
    };
    let library: gnulibmk::Library = (*first).clone();
    if libraries.len() > 1 {
        let archives: Vec<&str> = libraries.iter().map(|l| l.archive.as_str()).collect();
        notes.push(format!(
            "{}: several libraries ({}); only {} is emitted",
            mk_path.display(),
            archives.join(", "),
            library.archive
        ));
    }
    // a non-recursive Makefile.am names it `lib/libsed.a`
    let lib_name = library.archive.rsplit('/').next().unwrap_or("");
    // `libgnu.a`, libtool's `libgnu.la`
    let lib_name = ARCHIVE_SUFFIX_RE.replace(lib_name, "");
    let lib_name = lib_name.strip_prefix("lib").unwrap_or(&lib_name).to_string();
    let upper = NON_ALNUM_RE.replace_all(&lib_name, "_").to_uppercase();

    let private = wrapper_header_rules(package, &mk, mk_path, src, &prefix, &lib_name, &upper, state, notes)?;

    // -- sources ------------------------------------------------------------------
    let (mut src_conditions, mut platform_conditions, mut platform_exceptions) =
        condition_table(&library, src, state, notes, decisions, mk_path, &mk_text)?;
    let (mut conditional_srcs, mut platform_srcs, excluded_srcs, extra_unknown, mut plain_srcs) = classify_sources(
        &library,
        src,
        &prefix,
        state,
        notes,
        decisions,
        mk_path,
        &mk_text,
        &mut src_conditions,
        &mut platform_conditions,
        &mut platform_exceptions,
    )?;
    // The EXTRA sources no rule places (`extra_unknown`) are decided before SRC_CONDITIONS and
    // the conditional-sources rule are rendered below: a `src_condition:` decided as an
    // expression joins both (coreutils' asprintf.c under REPLACE_VASPRINTF); appended after
    // the literals were written, it was silently dropped while the decision counted as used.
    if !extra_unknown.is_empty() {
        // Sources other compiles include textually are not compiled on their own.
        let listed: Vec<String> = plain_srcs
            .iter()
            .chain(conditional_srcs.keys())
            .map(|p| after_prefix(p, &prefix).to_string())
            .collect();
        let included: IndexSet<String> = textual_includes(src, prefix.trim_end_matches('/'), &listed)
            .into_iter()
            .collect();
        for (path, source, cond_name) in &extra_unknown {
            if included.contains(path) {
                continue;
            }
            if let Some(labels) = KNOWN_EXTRA_PLATFORMS.get(source.path.as_str()) {
                for label in labels {
                    let entry = platform_srcs.entry(label.to_string()).or_default();
                    if !entry.contains(path) {
                        entry.push(path.clone());
                    }
                }
                let where_ = if labels.is_empty() {
                    "nowhere".to_string()
                } else {
                    format!("on {}", labels.join(", "))
                };
                notes.push(format!(
                    "{}: EXTRA source of module {}, compiled {where_} (the ported macro's host_os case)",
                    source.path,
                    opt_str(&source.module)
                ));
                continue;
            }
            let mut request = dec::Request::new(
                format!("src_condition:{cond_name}"),
                "src_condition",
                mk_name.clone(),
                format!(
                    "{} is an EXTRA source compiled by AC_LIBOBJ inside the ported macro of module {}; neither the \
                     port nor gnulib's replacement rule says when",
                    source.path,
                    opt_str(&source.module)
                ),
            );
            request
                .context
                .insert("module".to_string(), dec::ContextValue::from(source.module.clone()));
            let decision = decisions.resolve(&request)?;
            match decision {
                Some(decision) if !decision.never() => {
                    if decision.always() {
                        if !plain_srcs.contains(path) {
                            plain_srcs.push(path.clone());
                        }
                    } else if let Some(condition) = &decision.condition {
                        src_conditions.insert(cond_name.clone(), condition.clone());
                        state.src_condition_exprs.insert(cond_name.clone(), condition.clone());
                        conditional_srcs.insert(path.clone(), cond_name.clone());
                    }
                }
                _ => notes.push(format!(
                    "{}: EXTRA source of module {}; left out (undecided or never)",
                    source.path,
                    opt_str(&source.module)
                )),
            }
        }
    }
    if !conditional_srcs.is_empty() {
        let table: BTreeMap<&String, &String> = src_conditions
            .iter()
            .filter(|(_, cond)| cond.as_str() != NEVER_CONDITION)
            .collect();
        package.after.push(assign(
            "SRC_CONDITIONS",
            str_dict(table),
            &[
                "Conditions attached to each conditionally-compiled gnulib source: gl_INIT's",
                "gl_CONDITIONAL tests and the `if`s around AC_LIBOBJ, over the rules' results.",
            ],
        ));
        let sorted: IndexMap<String, String> = conditional_srcs
            .iter()
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut attrs: IndexMap<String, AttrValue> = IndexMap::new();
        attr(
            &mut attrs,
            "srcs",
            Raw::new(format!(
                "{{\n        src: SRC_CONDITIONS[name]\n        for src, name in {}.items()\n    }}",
                dict_literal(&sorted, "        ")
            )),
        );
        // `include`: each generated file includes its source by path, so
        // the source's own `#include "sibling.h"` (lib/unictype/*.c and
        // bitmap.h) resolves where the source lives; the library lists the
        // target in `deps` too, which is how the sources reach the compiler.
        attr(&mut attrs, "wrap", "include");
        // The <header>_h defaults (REPLACE_X=0, HAVE_X=1) come with the main
        // target's GNULIB_M4_DEFAULT_DEPS.
        attr(&mut attrs, "deps", vec![":autoconf"]);
        package.after.push(Statement::Rule(rule(
            "autoconf_srcs",
            format!("{prefix}{lib_name}_gnulib_conditional_srcs"),
            attrs,
            &[],
            Some("//autoconf:autoconf_srcs.bzl"),
        )));
    }
    let configmake: Vec<gnulibmk::Source> = built_sources(&mk, &[])
        .into_iter()
        .filter(|s| s.path.ends_with("configmake.h"))
        .collect();
    // `nodist_libgreputils_a_SOURCES = colorize.c` with a recipe: a source the
    // tree does not ship, written by its rule (or a `generated:` decision).
    let missing: Vec<gnulibmk::Source> = plain_srcs
        .iter()
        .filter(|p| !src.join(p).is_file())
        .map(|p| gnulibmk::Source {
            path: after_prefix(p, &prefix).to_string(),
            condition: None,
            module: None,
            extra: false,
        })
        .collect();
    let (written, excluded) = if !configmake.is_empty() || !missing.is_empty() {
        let sources: Vec<gnulibmk::Source> = configmake.into_iter().chain(missing).collect();
        generated_files(
            package,
            &mk,
            &prefix,
            &sources,
            src,
            notes,
            decisions,
            &library.archive,
            Some(&mut *state),
        )?
    } else {
        (Vec::new(), Vec::new())
    };
    plain_srcs.retain(|p| !excluded.contains(p));
    let written_sources: Vec<String> = written
        .iter()
        .filter(|w| SOURCE_SUFFIXES.iter().any(|suffix| w.ends_with(suffix)))
        .cloned()
        .collect();
    let written: Vec<String> = written.into_iter().filter(|w| !written_sources.contains(w)).collect();
    let all_plain: BTreeSet<String> = plain_srcs.iter().chain(&written_sources).cloned().collect();
    package.after.push(assign(
        format!("{upper}_SRCS"),
        AttrValue::strings(all_plain),
        &[&format!("{mk_name}: {}'s unconditional sources.", library.archive)],
    ));
    let mut srcs_expr = format!("{upper}_SRCS");
    if !conditional_srcs.is_empty() {
        srcs_expr.push_str(&format!(" + [\":{prefix}{lib_name}_gnulib_conditional_srcs\"]"));
    }
    // gnulib.mk lists a source under every module that compiles it (localename-
    // unsafe.c under GL_COND_OBJ_LOCALENAME_UNSAFE and _LIMITED): once it is
    // unconditional, the conditional and platform copies would duplicate it.
    for paths in platform_srcs.values_mut() {
        paths.retain(|q| !plain_srcs.contains(q));
    }
    let excluded_srcs: Vec<(String, Vec<String>)> = excluded_srcs
        .into_iter()
        .filter(|(q, _)| !plain_srcs.contains(q))
        .collect();
    let duplicated: Vec<String> = conditional_srcs
        .keys()
        .filter(|q| plain_srcs.contains(q))
        .cloned()
        .collect();
    for q in duplicated {
        conditional_srcs.shift_remove(&q);
    }
    if !excluded_srcs.is_empty() {
        // A source compiled everywhere but on a few platforms (localename's
        // limited variants: not on OpenBSD, AIX, Android): it is in every arm
        // of the select except those platforms'.
        for (_path, labels) in &excluded_srcs {
            for label in labels {
                platform_srcs.entry(label.clone()).or_default();
            }
        }
        for (path, labels) in &excluded_srcs {
            let arms: Vec<String> = platform_srcs
                .keys()
                .cloned()
                .chain([lower::DEFAULT_ARM.to_string()])
                .collect();
            for label in arms {
                if !labels.contains(&label) {
                    let entry = platform_srcs.entry(label).or_default();
                    if !entry.contains(path) {
                        entry.push(path.clone());
                    }
                }
            }
        }
    }
    if !platform_srcs.is_empty() {
        let mut arms: IndexMap<String, Vec<String>> = IndexMap::new();
        let mut labels: Vec<&String> = platform_srcs.keys().collect();
        labels.sort();
        for label in labels {
            if label != lower::DEFAULT_ARM {
                let mut paths = platform_srcs[label].clone();
                paths.sort();
                arms.insert(label.clone(), paths);
            }
        }
        let mut default_paths = platform_srcs.get(lower::DEFAULT_ARM).cloned().unwrap_or_default();
        default_paths.sort();
        arms.insert(lower::DEFAULT_ARM.to_string(), default_paths);
        package.after.push(assign(
            format!("{upper}_PLATFORM_SRCS"),
            Raw::new(format!("select({})", dict_of_lists(&arms, ""))),
            &[&format!(
                "{mk_name}: sources compiled only on some platforms (`case $host_os` conditionals such as \
                 OS_IS_NATIVE_WINDOWS and GL_COND_OBJ_WINDOWS_*)."
            )],
        ));
        srcs_expr.push_str(&format!(" + {upper}_PLATFORM_SRCS"));
    }
    let mut lib_attrs: IndexMap<String, AttrValue> = IndexMap::new();
    attr(&mut lib_attrs, "srcs", Raw::new(srcs_expr));
    attr(&mut lib_attrs, "copts", Raw::new(NO_WARNINGS));
    attr(&mut lib_attrs, "implementation_deps", vec![format!(":{private}")]);
    attr(&mut lib_attrs, "local_defines", vec!["HAVE_CONFIG_H"]);
    // configmake.h (`#define BINDIR "..."` per installation directory) is a
    // BUILT_SOURCES of gnulib.mk the library's own sources include.
    // regex.c includes regex_internal.c, strtoimax.c includes strtol.c: sources
    // read by other compiles, not compiled on their own.
    let all_sources: Vec<String> = plain_srcs
        .iter()
        .chain(conditional_srcs.keys())
        .chain(platform_srcs.values().flatten())
        .map(|p| after_prefix(p, &prefix).to_string())
        .collect();
    let textual: BTreeSet<String> = textual_includes(src, prefix.trim_end_matches('/'), &all_sources)
        .into_iter()
        .chain(written.iter().cloned())
        .chain(
            state
                .generated_includes
                .iter()
                .filter(|p| p.starts_with(&prefix))
                .cloned(),
        )
        .collect();
    if !textual.is_empty() {
        attr(&mut lib_attrs, "textual_hdrs", AttrValue::strings(textual));
    }
    if !conditional_srcs.is_empty() {
        attr(
            &mut lib_attrs,
            "deps",
            vec![format!(":{prefix}{lib_name}_gnulib_conditional_srcs")],
        );
    }
    let taken = program_names(src, &state.config_subdirs.iter().cloned().collect())?;
    let (name, alias) = library_target(&lib_dir, &library.archive, &taken);
    package.after.push(Statement::Rule(rule(
        "cc_library",
        name.clone(),
        lib_attrs,
        &[format!("{} ({mk_name}).", library.archive)],
        Some("@rules_cc//cc:cc_library.bzl"),
    )));
    if let Some(alias) = alias {
        let mut attrs: IndexMap<String, AttrValue> = IndexMap::new();
        attr(&mut attrs, "actual", format!(":{name}"));
        package.after.push(Statement::Rule(rule(
            "alias",
            alias,
            attrs,
            &[format!("{} under its archive name.", library.archive)],
            None,
        )));
    }
    Ok(Some(GnulibLibrary {
        directory: lib_dir,
        label: format!(":{name}"),
        archive: library.archive.clone(),
        private_headers_label: format!(":{private}"),
    }))
}

/// The wrapper headers of the gnulib library: `GL_INLINES`, the `.gl.h` sed rewrites, the
/// `autoconf_hdr` comprehensions over the unconditionally generated headers (`<UPPER>_GENERATED_HDRS`)
/// and the conditional ones (`GNULIB_COND_HDR_STEMS`, picked by `cc_gnulib_conditional_hdrs`), and
/// the private headers library that carries them all.  Returns that library's name.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wrapper_header_rules(
    package: &mut Package,
    mk: &gnulibmk::Makefile,
    mk_path: &Path,
    src: &Path,
    prefix: &str,
    lib_name: &str,
    upper: &str,
    state: &mut ProjectState,
    notes: &mut Vec<String>,
) -> Result<String, DecisionError> {
    let mk_name = path_name(mk_path);
    let inlines: IndexMap<String, String> = GL_INLINES
        .iter()
        .filter(|(_, file)| under(src, prefix, file).is_file())
        .map(|(marker, file)| (marker.to_string(), format!("{prefix}{file}")))
        .collect();
    if !inlines.is_empty() {
        package.after.push(assign(
            "GL_INLINES",
            str_dict(inlines.iter()),
            &["Snippet files gnulib's `make` splices into each generated header."],
        ));
    }
    let inlines_expr = if inlines.is_empty() { "{}" } else { "GL_INLINES" };

    let mut generated: IndexMap<String, &gnulibmk::GeneratedHeader> = IndexMap::new();
    for header in mk.headers.iter().filter(|h| h.condition.is_none()) {
        generated.insert(header.out.clone(), header);
    }
    let mut conditional: Vec<gnulibmk::GeneratedHeader> =
        mk.headers.iter().filter(|h| h.condition.is_some()).cloned().collect();
    conditional.extend(echo_wrapper_headers(mk, prefix, state, notes));
    state
        .templates
        .extend(mk.headers.iter().map(|h| under(src, prefix, &h.template)));
    state.generated_headers.extend(
        mk.headers
            .iter()
            .chain(&conditional)
            .map(|h| format!("{prefix}{}", h.out)),
    );
    // The `.gl.h` headers are glibc files rewritten by the recipe's sed script
    // (`s|__glibc_likely|_GL_LIKELY|g`, `/libc_hidden_proto/d`): the same
    // rewrites as substitutions, a deleted line commented out, applied to every
    // generated header as the hand overlays do (the strings occur nowhere else).
    let mut rewrites: IndexMap<String, String> = IndexMap::new();
    for header in &mk.headers {
        if header.out.ends_with(".gl.h") {
            let recipe = mk.recipes.get(&header.out).map(Vec::as_slice).unwrap_or(&[]);
            rewrites.extend(sed_rewrites(recipe));
        }
    }
    let substitutions_expr = if rewrites.is_empty() {
        None
    } else {
        Some("GL_SUBSTITUTIONS")
    };
    if !rewrites.is_empty() {
        let sorted: BTreeMap<&String, &String> = rewrites.iter().collect();
        package.after.push(assign(
            "GL_SUBSTITUTIONS",
            str_dict(sorted),
            &[&format!(
                "{mk_name}: the sed rewrites of the glibc-derived `.gl.h` headers."
            )],
        ));
    }
    let generated_dir = format!("{prefix}{GNULIB_GENERATED_DIR}");
    if !generated.is_empty() {
        let mut outs: Vec<&String> = generated.keys().collect();
        outs.sort();
        let table: IndexMap<String, AttrValue> = outs
            .iter()
            .map(|out| {
                (
                    format!("{generated_dir}/{out}"),
                    AttrValue::Str(format!("{prefix}{}", generated[*out].template)),
                )
            })
            .collect();
        package.after.push(assign(
            format!("{upper}_GENERATED_HDRS"),
            AttrValue::Dict(table),
            &[&format!(
                "{mk_name} BUILT_SOURCES: the wrapper headers generated unconditionally, written to {generated_dir}/: \
                 a tree that ships a maintainer's copy of a header next to its .in.h template (grub's gnulib) keeps \
                 its file, and the rendered one comes first on the include path."
            )],
        ));
        let substitutions_line = match substitutions_expr {
            Some(expr) => format!("        substitutions = {expr},\n"),
            None => String::new(),
        };
        package.after.push(Statement::Raw(Raw::new(format!(
            "[\n    autoconf_hdr(\n        name = hdr.replace(\"{GNULIB_GENERATED_DIR}/\", \"\").replace(\"/\", \
             \"_\").replace(\".\", \"_\"),\n        out = hdr,\n        inlines = {inlines_expr},\n        mode = \
             \"subst\",\n{substitutions_line}        template = template,\n        deps = [\":autoconf\"],\n    \
             )\n    for hdr, template in {upper}_GENERATED_HDRS.items()\n]"
        ))));
    }
    let mut conditions: IndexMap<String, String> = IndexMap::new();
    // stem -> header path, where it is not `<stem>.h` (selinux/context.h)
    let mut outs: IndexMap<String, String> = IndexMap::new();
    for header in &conditional {
        // bison's stdbool.h: an older gnulib's AM_CONDITIONAL([GL_GENERATE_STDBOOL_H])
        // inside the ported macro, which the port (a newer gnulib) no longer has:
        // the system header suffices on every supported compiler.
        if header_condition(header).starts_with("GL_GENERATE_") {
            state.generate_defaults.insert(header_condition(header).to_string());
        }
    }
    // stem -> template, where it is not `<stem>.in.h` (se-context.in.h)
    let mut templates: IndexMap<String, String> = IndexMap::new();
    // stem -> marker -> the rule rendering a second input file
    let mut appended: IndexMap<String, IndexMap<String, Rule>> = IndexMap::new();
    let dir_slug = {
        let trimmed = prefix.trim_end_matches('/');
        if trimmed.is_empty() { "lib" } else { trimmed }.replace('/', "_")
    };
    if !conditional.is_empty() {
        let mut stems: Vec<String> = Vec::new();
        for header in &conditional {
            let stem = gnulibmk::header_stem(&header.out);
            stems.push(stem.clone());
            if header.out != format!("{stem}.h") {
                outs.insert(stem.clone(), header.out.clone());
            }
            if header.template != format!("{stem}.in.h") {
                templates.insert(stem.clone(), header.template.clone());
            }
            let expected_var = gnulibmk::generate_variable(&header.out);
            let header_cond = header_condition(header);
            if header_cond != expected_var {
                // make's glob.h under the `else` of `if USE_SYSTEM_GLOB`: an AM_CONDITIONAL the
                // script lowered is spelled over configure's results; a gnulib switch
                // (GL_GENERATE_X_H, gl_GNULIB_ENABLED_x) is the substituted true/false.
                let known = am_condition(header_cond, state);
                let lowered = known.as_ref().map(|k| lower_gnulib(k, state));
                let expr = lowered
                    .as_ref()
                    .filter(|l| l.ok())
                    .and_then(|l| l.expr.clone())
                    .filter(|e| !e.is_empty());
                if let Some(expr) = expr {
                    conditions.insert(stem.clone(), expr);
                } else if let Some(rest) = header_cond.strip_prefix('!') {
                    conditions.insert(stem.clone(), format!("{rest}!=true"));
                } else {
                    conditions.insert(stem.clone(), format!("{header_cond}==true"));
                }
                if header_cond.starts_with("gl_GNULIB_ENABLED_") {
                    state.enabled_switches.insert(header_cond.to_string());
                }
            }
            if !header.extra_inputs.is_empty() {
                appended.insert(
                    stem.clone(),
                    appended_inputs(mk, mk_path, src, prefix, header, &stem, &dir_slug, notes)?,
                );
            }
        }
        package.after.push(assign(
            "GNULIB_COND_HDR_STEMS",
            AttrValue::strings(stems),
            &[
                "The wrapper headers generated only when the matching `GL_GENERATE_*_H` says the",
                "system header is missing or unusable.  Each is processed unconditionally into",
                "`_gnulib_cond/` and `cc_gnulib_conditional_hdrs` picks the ones whose condition holds,",
                "placing them at their path under `_gnulib_cond/` (`selinux/context.h` included).",
            ],
        ));
        if !outs.is_empty() {
            package.after.push(assign(
                "GNULIB_COND_HDR_OUTS",
                str_dict(outs.iter()),
                &["Headers in a subdirectory: their path, where it is not `<stem>.h`."],
            ));
        }
        if !templates.is_empty() {
            package.after.push(assign(
                "GNULIB_COND_HDR_TEMPLATES",
                str_dict(templates.iter()),
                &["Templates not named `<stem>.in.h` (gnulib's se-context.in.h for selinux/context.h)."],
            ));
        }
        let out_expr = if outs.is_empty() {
            "stem + \".h\""
        } else {
            "GNULIB_COND_HDR_OUTS.get(stem, stem + \".h\")"
        };
        let template_expr = if templates.is_empty() {
            format!("\"{prefix}{{}}.in.h\".format(stem)")
        } else {
            format!("\"{prefix}\" + GNULIB_COND_HDR_TEMPLATES.get(stem, stem + \".in.h\")")
        };
        let mut cond_inlines_expr = inlines_expr.to_string();
        if appended.values().any(|halves| !halves.is_empty()) {
            for halves in appended.values() {
                package.after.extend(halves.values().cloned().map(Statement::Rule));
            }
            let table: IndexMap<String, AttrValue> = appended
                .iter()
                .filter(|(_, halves)| !halves.is_empty())
                .map(|(stem, halves)| {
                    (
                        stem.clone(),
                        AttrValue::Dict(
                            halves
                                .iter()
                                .map(|(marker, rule)| (marker.clone(), AttrValue::Str(format!(":{}", rule.name))))
                                .collect(),
                        ),
                    )
                })
                .collect();
            package.after.push(assign(
                "GNULIB_COND_HDR_INLINES",
                AttrValue::Dict(table),
                &[
                    "Snippets spliced into one particular wrapper on top of GL_INLINES: a second file",
                    &format!("{mk_name}'s recipe appends to the header, rendered through the recipe's sed."),
                ],
            ));
            cond_inlines_expr = if inlines.is_empty() {
                "GNULIB_COND_HDR_INLINES.get(stem, {})".to_string()
            } else {
                format!("{inlines_expr} | GNULIB_COND_HDR_INLINES.get(stem, {{}})")
            };
        }
        package.after.push(Statement::Raw(Raw::new(format!(
            "[\n    autoconf_hdr(\n        name = \"{dir_slug}_{{}}_h_processed\".format(stem.replace(\"-\", \
             \"_\")),\n        out = \"_gnulib_cond/\" + {out_expr},\n        inlines = {cond_inlines_expr},\n        \
             mode = \"subst\",\n        template = {template_expr},\n        deps = [\":autoconf\"],\n    )\n    for \
             stem in GNULIB_COND_HDR_STEMS\n]"
        ))));
        if !conditions.is_empty() {
            package.after.push(assign(
                "GNULIB_COND_HDR_CONDITIONS",
                str_dict(conditions.iter()),
                &["Headers whose automake conditional is not the usual GL_GENERATE_<STEM>_H."],
            ));
        }
        let cond_expr = if conditions.is_empty() {
            "\"GL_GENERATE_{}_H\".format(stem.upper().replace(\"-\", \"_\"))"
        } else {
            "GNULIB_COND_HDR_CONDITIONS.get(stem, \"GL_GENERATE_{}_H\".format(stem.upper().replace(\"-\", \"_\")))"
        };
        let mut attrs: IndexMap<String, AttrValue> = IndexMap::new();
        attr(
            &mut attrs,
            "hdrs",
            Raw::new(format!(
                "{{\n        \":{dir_slug}_{{}}_h_processed\".format(stem.replace(\"-\", \"_\")): {cond_expr}\n        \
                 for stem in GNULIB_COND_HDR_STEMS\n    }}"
            )),
        );
        // GL_GENERATE_ICONV_H and the like: the header ports' :defaults the
        // main target reads (GNULIB_M4_DEFAULT_DEPS) where the project
        // configures no such header itself.
        attr(&mut attrs, "deps", vec![":autoconf"]);
        // `_gnulib_cond/selinux/context.h` is included as <selinux/context.h>.
        attr(&mut attrs, "strip_include_prefix", "_gnulib_cond");
        package.after.push(Statement::Rule(rule(
            "cc_gnulib_conditional_hdrs",
            format!("{prefix}{lib_name}_gnulib_conditional_hdrs"),
            attrs,
            &[],
            Some("//gnulib:conditional_hdrs.bzl"),
        )));
    }

    let private = format!("{prefix}{lib_name}_private_headers");
    // The glob leaves out the templates and any shipped copy of a header the library generates
    // (both generated unconditionally and conditionally): the rendered one is the header.
    let shipped: BTreeSet<String> = generated
        .keys()
        .map(|out| format!("{prefix}{out}"))
        .chain(conditional.iter().map(|h| format!("{prefix}{}", h.out)))
        .collect();
    let dir = if prefix.is_empty() { "." } else { prefix };
    let template_patterns = header_patterns(src, [dir], ".in.h");
    let exclude_items: Vec<String> = template_patterns
        .into_iter()
        .chain(shipped.into_iter().filter(|p| src.join(p).is_file()))
        .collect();
    let exclude = list_literal(&exclude_items, "        ");
    let hdrs = Raw::new(format!(
        "glob(\n        {},\n        # The templates are inputs of the autoconf_hdr targets, not headers.\n        \
         exclude = {exclude},\n    )",
        list_literal(&header_patterns(src, [dir], ".h"), "        ")
    ));
    let generated_lib = format!("{prefix}{lib_name}_gnulib_generated_hdrs");
    if !generated.is_empty() {
        // The rendered headers under their own include root, as the conditional ones: a `-I`
        // that comes before the source directory's `-isystem`, so a stale shipped copy never
        // shadows them.
        let mut attrs: IndexMap<String, AttrValue> = IndexMap::new();
        attr(&mut attrs, "hdrs", Raw::new(format!("{upper}_GENERATED_HDRS.keys()")));
        attr(&mut attrs, "strip_include_prefix", generated_dir.clone());
        attr(&mut attrs, "visibility", vec!["//:__subpackages__"]);
        package.after.push(Statement::Rule(rule(
            "cc_library",
            generated_lib.clone(),
            attrs,
            &[],
            Some("@rules_cc//cc:cc_library.bzl"),
        )));
    }
    let mut private_attrs: IndexMap<String, AttrValue> = IndexMap::new();
    attr(&mut private_attrs, "hdrs", hdrs);
    let include_dir = prefix.trim_end_matches('/');
    attr(
        &mut private_attrs,
        "includes",
        vec![if include_dir.is_empty() { "." } else { include_dir }],
    );
    // the module's own test packages
    attr(&mut private_attrs, "visibility", vec!["//:__subpackages__"]);
    let mut private_deps: Vec<String> = config_deps(state);
    if !generated.is_empty() {
        private_deps.push(format!(":{generated_lib}"));
    }
    if !conditional.is_empty() {
        private_deps.push(format!(":{prefix}{lib_name}_gnulib_conditional_hdrs"));
    }
    private_deps.sort_by_key(|label| label_sort_key(label));
    attr(&mut private_attrs, "deps", private_deps);
    package.after.push(Statement::Rule(rule(
        "cc_library",
        private.clone(),
        private_attrs,
        &[],
        Some("@rules_cc//cc:cc_library.bzl"),
    )));
    Ok(private)
}

/// `< $(srcdir)/verify.h`; a non-recursive gnulib.mk reads `$(top_srcdir)/lib/verify.h`.
static SRCDIR_INPUT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<\s*\$\((?:top_)?srcdir\)/(\S+)").expect("a valid pattern"));

/// The second input file a wrapper header's recipe appends after the template (gnulib's
/// `assert.h`: `verify.h` through a sed that keeps its `static_assert` half), as an
/// `autoconf_hdr` rendering that file with the sed as substitutions, keyed by the template's
/// closing comment where it is spliced in (`/* The definition of static_assert is copied
/// here.  */`, the template's last line).  A recipe the converter cannot follow is noted.
#[allow(clippy::too_many_arguments)]
pub(crate) fn appended_inputs(
    mk: &gnulibmk::Makefile,
    mk_path: &Path,
    src: &Path,
    prefix: &str,
    header: &gnulibmk::GeneratedHeader,
    stem: &str,
    dir_slug: &str,
    notes: &mut Vec<String>,
) -> Result<IndexMap<String, Rule>, DecisionError> {
    let mk_name = path_name(mk_path);
    let mut halves: IndexMap<String, Rule> = IndexMap::new();
    let recipe: Vec<String> = mk
        .recipes
        .get(&header.out)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .map(|line| line.trim_end_matches('\\').trim().to_string())
        .collect();
    let recipe = recipe.join(" ");
    // `{ sed ... < $(srcdir)/assert.in.h && sed ... < $(srcdir)/verify.h; } > $@-t`: the
    // program for each input is what precedes its redirection.
    let mut programs: IndexMap<String, String> = IndexMap::new();
    let mut last_end = 0;
    for captures in SRCDIR_INPUT_RE.captures_iter(&recipe) {
        let whole = captures.get(0).expect("group 0 always takes part");
        programs.insert(
            captures[1].trim_end_matches(';').to_string(),
            recipe[last_end..whole.start()].to_string(),
        );
        last_end = whole.end();
    }
    let template = under(src, prefix, &header.template);
    let template_text = read_text(&template)?;
    let marker = py_splitlines(&template_text)
        .into_iter()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .to_string();
    for extra in &header.extra_inputs {
        let program = programs
            .iter()
            .find(|(name, _)| name.rsplit('/').next() == Some(extra.as_str()))
            .map(|(_, program)| program);
        let commands = match program {
            Some(program) if program.contains("sed") => sedtext::parse(program),
            _ => None,
        };
        let source = under(src, prefix, extra);
        let mut substitutions: Option<BTreeMap<String, String>> = None;
        let reason: Option<String> = match &commands {
            None => Some("its recipe is not a sed the converter follows".to_string()),
            Some(commands) => {
                if !source.is_file() {
                    Some(format!("{prefix}{extra} is not in the tree"))
                } else if !sedtext::is_comment_line(&marker)
                    || GL_INLINES.contains_key(marker.as_str())
                    || halves.contains_key(&marker)
                {
                    Some(format!(
                        "{} does not end with a comment line to splice it at",
                        header.template
                    ))
                } else {
                    substitutions = sedtext::substitutions(commands, &read_text(&source)?);
                    if substitutions.is_none() {
                        Some("the recipe's sed has no equivalent as exact substitutions".to_string())
                    } else {
                        None
                    }
                }
            }
        };
        if let Some(reason) = reason {
            notes.push(format!(
                "{prefix}{}: also assembled from {prefix}{extra}, left out: {reason}",
                header.out
            ));
            continue;
        }
        let substitutions = substitutions.expect("a reason is noted when the substitutions are missing");
        let extra_stem = extra.rsplit_once('.').map_or(extra.as_str(), |(stem, _)| stem);
        let mut attrs: IndexMap<String, AttrValue> = IndexMap::new();
        attr(&mut attrs, "out", format!("_gnulib_cond/{stem}-{extra}"));
        attr(&mut attrs, "mode", "subst");
        if !substitutions.is_empty() {
            attr(&mut attrs, "substitutions", str_dict(substitutions.iter()));
        }
        attr(&mut attrs, "template", format!("{prefix}{extra}"));
        attr(&mut attrs, "deps", vec![":autoconf"]);
        halves.insert(
            marker.clone(),
            rule(
                "autoconf_hdr",
                format!("{dir_slug}_{}_h_{}", stem.replace('-', "_"), slug(extra_stem)),
                attrs,
                &[
                    format!(
                        "{} is assembled from two files: {}, then {extra} through",
                        header.out, header.template
                    ),
                    format!("the sed of {mk_name}'s recipe, here as substitutions (a range the sed"),
                    "deletes is fenced off with `#if 0`).  For assert.h that half supplies a one-argument".to_string(),
                    "`_Static_assert` to compilers predating C23 (gcc < 9).".to_string(),
                ],
                Some("//autoconf:autoconf_hdr.bzl"),
            ),
        );
    }
    Ok(halves)
}

/// Record a `src_condition:` decision for `cond_name` in the condition table: ALWAYS as
/// `ALWAYS_CONDITION`, NEVER as `NEVER_CONDITION`, an expression as itself (and as an expression
/// whose providers `condition_providers` pulls in).  Returns the word or expression for a note.
pub(crate) fn apply_src_decision(
    decision: &dec::Decision,
    cond_name: &str,
    src_conditions: &mut IndexMap<String, String>,
    state: &mut ProjectState,
) -> String {
    if let Some(condition) = &decision.condition {
        src_conditions.insert(cond_name.to_string(), condition.clone());
        state
            .src_condition_exprs
            .insert(cond_name.to_string(), condition.clone());
        return condition.clone();
    }
    if decision.always() {
        src_conditions.insert(cond_name.to_string(), ALWAYS_CONDITION.to_string());
        return "ALWAYS".to_string();
    }
    src_conditions.insert(cond_name.to_string(), NEVER_CONDITION.to_string());
    "NEVER".to_string()
}

/// The automake conditional a conditionally generated wrapper header is under (the
/// `conditional` list of `wrapper_header_rules` holds no header without one).
pub(crate) fn header_condition(header: &gnulibmk::GeneratedHeader) -> &str {
    header.condition.as_deref().unwrap_or_else(|| {
        panic!(
            "{}: generated unconditionally, not a conditional wrapper header",
            header.out
        )
    })
}

/// The expression `KNOWN_AM_CONDITIONS` spells for a condition whose description names one of
/// its macros.
fn known_am_condition<'a, I>(descriptions: I) -> Option<String>
where
    I: IntoIterator<Item = &'a String>,
{
    let descriptions: Vec<&String> = descriptions.into_iter().collect();
    KNOWN_AM_CONDITIONS
        .iter()
        .find(|(macro_name, _)| descriptions.iter().any(|d| d.contains(macro_name)))
        .map(|(_, expr)| expr.to_string())
}

/// gl_INIT's conditions (`state.src_conditions`) as the library spells them: an expression over
/// the rules' results per condition name (`1` for one that always holds), the constraint labels a
/// purely host-OS condition holds on (`platform_conditions`), or the ones it does not hold on
/// (`platform_exceptions`); what none of those express is a `src_condition:` decision when a
/// source is under it.
pub(crate) fn condition_table(
    library: &gnulibmk::Library,
    src: &Path,
    state: &mut ProjectState,
    notes: &mut Vec<String>,
    decisions: &mut Decisions,
    mk_path: &Path,
    mk_text: &str,
) -> Result<ConditionTable, DecisionError> {
    let mk_name = path_name(mk_path);
    let mut src_conditions: IndexMap<String, String> = IndexMap::new();
    // cond name -> constraint labels where it holds
    let mut platform_conditions: IndexMap<String, Vec<String>> = IndexMap::new();
    // cond name -> constraint labels where it does NOT hold
    let mut platform_exceptions: IndexMap<String, Vec<String>> = IndexMap::new();
    // gl_INIT declares a gl_CONDITIONAL for every module's object whether or
    // not this Makefile compiles one under it (LIBC_IS_GNU, LIBC_IS_MUSL and
    // PLATFORM_IS_MINGW guard nothing in most trees): only a condition a
    // source is under is worth a decision.
    let guarding: IndexSet<&str> = library
        .sources
        .iter()
        .filter_map(|source| source.condition.as_deref().filter(|c| !c.is_empty()))
        .collect();
    // gl_ERROR: `m4_ifdef([gl_HAVE_MODULE_VERROR], [COMPILE_ERROR_C=1], ...)`: with
    // the verror module (m4), error.c is compiled whatever the system has; the
    // error_h port's COMPILE_ERROR_C knows only the system's entry points.
    if library.sources.iter().any(|source| source.path.ends_with("verror.c")) || gnulib_modules(src).contains("verror")
    {
        src_conditions.insert("GL_COND_OBJ_ERROR".to_string(), "1".to_string());
        notes.push(
            "GL_COND_OBJ_ERROR: the verror module is present, so error.c is compiled unconditionally \
             (gl_HAVE_MODULE_VERROR)"
                .to_string(),
        );
    }
    let all_conditions = state.src_conditions.clone();
    for (cond_name, conds) in &all_conditions {
        // A hand-added `src_condition:` decision overrides the derived condition, the verror
        // heuristic above included (the docs' promise): a gnulib.mk older than the ports' gnulib
        // tests a cache variable the port no longer sets, or spells the condition in a way the
        // lowering cannot follow.  The note keeps the override auditable once a newer gnulib.mk
        // derives the right condition itself.
        let descriptions: Vec<String> = conds.iter().map(describe).collect();
        let decided = decisions.optional(&format!("src_condition:{cond_name}"), "src_condition")?;
        if let Some(decided) = decided {
            let applied = apply_src_decision(&decided, cond_name, &mut src_conditions, state);
            let derived = descriptions.join(" || ");
            notes.push(format!(
                "{cond_name}: condition decided {applied} (gl_INIT's: {derived})"
            ));
            continue;
        }
        if src_conditions.contains_key(cond_name) {
            continue; // settled above
        }
        if cond_name.starts_with("gl_GNULIB_ENABLED_") {
            // conditional dependencies: every module is enabled
            src_conditions.insert(cond_name.clone(), "1".to_string());
            continue;
        }
        let cond = df::disj(conds.iter().cloned());
        let lowered = lower_gnulib(&cond, state);
        if lowered.ok() && lowered.expr.is_none() {
            // grep's `AC_LIBOBJ([mbsrtoc32s-state])` at gl_INIT's top level
            src_conditions.insert(cond_name.clone(), "1".to_string());
            continue;
        }
        if lowered.ok()
            && let Some(expr) = lowered.expr.as_ref().filter(|e| !e.is_empty())
        {
            src_conditions.insert(cond_name.clone(), expr.clone());
            state.src_condition_exprs.insert(cond_name.clone(), expr.clone());
            continue;
        }
        if let Some(labels) = platform_labels(Some(&cond)) {
            platform_conditions.insert(cond_name.clone(), labels);
            let unmatched = lower::unmatched_patterns(&cond);
            if !unmatched.is_empty() {
                notes.push(format!(
                    "{cond_name}: host_os patterns without a Bazel constraint: {}",
                    unmatched.join(", ")
                ));
            }
            continue;
        }
        if let Some(everywhere_but) = crate::common::platform_exceptions(Some(&cond)) {
            platform_exceptions.insert(cond_name.clone(), everywhere_but);
            continue;
        }
        let spelled = known_am_condition(&descriptions).or_else(|| {
            KNOWN_SRC_CONDITIONS
                .iter()
                .find(|(name, _)| *name == cond_name)
                .map(|(_, expr)| expr.to_string())
        });
        if let Some(spelled) = spelled {
            src_conditions.insert(cond_name.clone(), spelled.clone());
            state.src_condition_exprs.insert(cond_name.clone(), spelled);
            continue;
        }
        if !guarding.contains(cond_name.as_str()) {
            continue;
        }
        let why = lowered
            .unknown
            .clone()
            .filter(|unknown| !unknown.is_empty())
            .unwrap_or_else(|| "always".to_string());
        let mut request = dec::Request::new(
            format!("src_condition:{cond_name}"),
            "src_condition",
            mk_name.clone(),
            format!("the condition for the sources under {cond_name} cannot be expressed ({why})"),
        );
        request.context = am_block(mk_text, &mk_name, cond_name);
        request
            .context
            .insert("conditions".to_string(), dec::ContextValue::from(descriptions.clone()));
        if let Some(decision) = decisions.resolve(&request)? {
            apply_src_decision(&decision, cond_name, &mut src_conditions, state);
        }
    }
    Ok((src_conditions, platform_conditions, platform_exceptions))
}

/// `<NAME>` for a source's path without its last two characters (`.c`), as gnulib spells the
/// `GL_COND_OBJ_<NAME>` conditional and the `HAVE_<NAME>` / `REPLACE_<NAME>` results.
fn source_upper(path: &str) -> String {
    NON_ALNUM_RE.replace_all(&drop_last(path, 2), "_").to_uppercase()
}

/// Every source of the library by how it is compiled: under a condition expression
/// (path -> condition name), on some platforms (constraint label -> paths), everywhere but on
/// some (path, labels), an EXTRA source of a used module no rule places yet (for the caller to
/// decide), or unconditionally.  Conditions met on the way (a gnulib.mk `else` branch, an
/// automake conditional of the Makefile.am, gnulib's replacement rule) join the tables.
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_sources(
    library: &gnulibmk::Library,
    src: &Path,
    prefix: &str,
    state: &mut ProjectState,
    notes: &mut Vec<String>,
    decisions: &mut Decisions,
    mk_path: &Path,
    mk_text: &str,
    src_conditions: &mut IndexMap<String, String>,
    platform_conditions: &mut IndexMap<String, Vec<String>>,
    platform_exceptions: &mut IndexMap<String, Vec<String>>,
) -> Result<ClassifiedSources, DecisionError> {
    let mk_name = path_name(mk_path);
    let mut conditional_srcs: IndexMap<String, String> = IndexMap::new();
    // constraint label -> sources
    let mut platform_srcs: IndexMap<String, Vec<String>> = IndexMap::new();
    // (source, constraint labels it is left out on)
    let mut excluded_srcs: Vec<(String, Vec<String>)> = Vec::new();
    // EXTRA sources of used modules, no rule applies
    let mut extra_unknown: Vec<(String, gnulibmk::Source, String)> = Vec::new();
    let mut plain_srcs: Vec<String> = Vec::new();
    let push_plain = |plain_srcs: &mut Vec<String>, path: &str| {
        if !plain_srcs.iter().any(|p| p == path) {
            plain_srcs.push(path.to_string());
        }
    };
    // a file under X and under !X is unconditional
    for source in simplified_conditions(&library.sources) {
        let mut source = source;
        if gnulibmk::YACC_SUFFIXES
            .iter()
            .any(|suffix| source.path.ends_with(suffix))
        {
            // parse-datetime.y: the tarball ships the bison output next to it
            // (automake distributes it); compile that, as the hand overlays do.
            let stem = source
                .path
                .rsplit_once('.')
                .map_or(source.path.as_str(), |(stem, _)| stem);
            let shipped = format!("{stem}.c");
            if under(src, prefix, &shipped).is_file() {
                source = gnulibmk::Source {
                    path: shipped,
                    condition: source.condition.clone(),
                    module: source.module.clone(),
                    extra: source.extra,
                };
            } else {
                notes.push(format!("{}: yacc source without a shipped .c; left out", source.path));
                continue;
            }
        }
        if ![".c", ".cc", ".cpp"].iter().any(|suffix| source.path.ends_with(suffix)) {
            continue;
        }
        let path = format!("{prefix}{}", source.path);
        let condition = source.condition.clone().filter(|c| !c.is_empty());
        if let Some(cond_name) = condition {
            if cond_name.starts_with("gl_GNULIB_ENABLED_") {
                // conditional dependencies: every module is enabled
                src_conditions
                    .entry(cond_name.clone())
                    .or_insert_with(|| "1".to_string());
            }
            if src_conditions.get(&cond_name).map(String::as_str) == Some(NEVER_CONDITION) {
                notes.push(format!(
                    "{}: left out (src_condition:{cond_name} is NEVER)",
                    source.path
                ));
                continue;
            }
            if cond_name.starts_with('!')
                && !cond_name.contains(" && ")
                && !src_conditions.contains_key(&cond_name)
                && !platform_conditions.contains_key(&cond_name)
                && !platform_exceptions.contains_key(&cond_name)
            {
                // gnulib.mk's `else` branch (m4's localename-unsafe.c, under `if
                // GL_COND_OBJ_LOCALENAME_UNSAFE_LIMITED` else): the conditional's negation.
                let base = &cond_name[1..];
                if src_conditions.get(base).map(String::as_str) == Some(ALWAYS_CONDITION) {
                    notes.push(format!(
                        "{}: under the else of `if {base}`, which always holds here; left out",
                        source.path
                    ));
                    continue;
                }
                if src_conditions.get(base).map(String::as_str) == Some(NEVER_CONDITION) {
                    // The `if` arm never compiles: the else arm always does.
                    push_plain(&mut plain_srcs, &path);
                    continue;
                }
                let decided_base = decisions.optional(&format!("src_condition:{base}"), "src_condition")?;
                if let Some(decided_condition) = decided_base.as_ref().and_then(|d| d.condition.as_ref()) {
                    // The decided expression, not the derived one, is what the else arm negates.
                    let negated = format!("!({decided_condition})");
                    src_conditions.insert(cond_name.clone(), negated.clone());
                    state.src_condition_exprs.insert(cond_name.clone(), negated);
                } else if let Some(base_conds) = state.src_conditions.get(base) {
                    let negated = lower_gnulib(&df::neg(df::disj(base_conds.iter().cloned())), state);
                    if negated.ok()
                        && let Some(expr) = negated.expr.as_ref().filter(|e| !e.is_empty())
                    {
                        src_conditions.insert(cond_name.clone(), expr.clone());
                        state.src_condition_exprs.insert(cond_name.clone(), expr.clone());
                    } else if negated.ok() {
                        push_plain(&mut plain_srcs, &path);
                        continue;
                    }
                }
                if let Some(labels) = platform_conditions.get(base) {
                    platform_exceptions.insert(cond_name.clone(), labels.clone());
                } else if let Some(labels) = platform_exceptions.get(base) {
                    platform_conditions.insert(cond_name.clone(), labels.clone());
                }
            }
            if let Some(labels) = platform_exceptions.get(&cond_name) {
                excluded_srcs.push((path, labels.clone()));
                continue;
            }
            if !src_conditions.contains_key(&cond_name) && !platform_conditions.contains_key(&cond_name) {
                let known = am_condition(&cond_name, state);
                let labels = platform_labels(known.as_ref());
                if cond_name.starts_with("GL_GENERATE_") {
                    src_conditions.insert(cond_name.clone(), format!("{cond_name}==true"));
                } else if let Some(labels) = labels {
                    platform_conditions.insert(cond_name.clone(), labels);
                } else {
                    // gnulib's HAVE_* shell variables are substs with a define of
                    // the same name; the rules want the subst named outright.
                    let lowered = known.as_ref().map(|k| lower_gnulib(k, state));
                    let known_description = known.as_ref().map(describe);
                    let spelled = known_am_condition(known_description.iter());
                    let expr = lowered
                        .as_ref()
                        .filter(|l| l.ok())
                        .and_then(|l| l.expr.clone())
                        .filter(|e| !e.is_empty());
                    if let Some(expr) = expr {
                        src_conditions.insert(cond_name.clone(), expr);
                    } else if let Some(spelled) = spelled {
                        src_conditions.insert(cond_name.clone(), spelled);
                    } else if let Some(port_condition) = state.port_conditionals.get(&cond_name) {
                        // AM_CONDITIONAL in a ported m4: the port's <NAME>_TRUE subst says when.
                        src_conditions.insert(cond_name.clone(), port_condition.clone());
                    } else {
                        let mut request = dec::Request::new(
                            format!("src_condition:{cond_name}"),
                            "src_condition",
                            mk_name.clone(),
                            format!(
                                "{} is compiled only `if {cond_name}`, an automake conditional the converter did \
                                 not follow",
                                source.path
                            ),
                        );
                        request.context = am_block(mk_text, &mk_name, &cond_name);
                        request.context.insert(
                            "am_conditional".to_string(),
                            dec::ContextValue::from(known_description.clone()),
                        );
                        let decision = decisions.resolve(&request)?;
                        let Some(decision) = decision.filter(|d| !d.never()) else {
                            notes.push(format!(
                                "{}: left out (`if {cond_name}` undecided or never)",
                                source.path
                            ));
                            continue;
                        };
                        if decision.always() {
                            src_conditions.insert(cond_name.clone(), "1".to_string());
                        } else if let Some(condition) = &decision.condition {
                            src_conditions.insert(cond_name.clone(), condition.clone());
                            state.src_condition_exprs.insert(cond_name.clone(), condition.clone());
                        }
                    }
                }
            }
            if src_conditions.get(&cond_name).map(String::as_str) == Some("1") {
                // Decided ALWAYS: an ordinary source, not a wrapper under a condition.
                push_plain(&mut plain_srcs, &path);
                continue;
            }
            if let Some(labels) = platform_conditions.get(&cond_name) {
                for label in labels {
                    platform_srcs.entry(label.clone()).or_default().push(path.clone());
                }
                continue;
            }
            conditional_srcs.insert(path, cond_name);
        } else if source.extra {
            let cond_name = format!("GL_COND_OBJ_{}", source_upper(&source.path));
            if let Some(labels) = platform_exceptions.get(&cond_name) {
                excluded_srcs.push((path, labels.clone()));
                continue;
            }
            if let Some(labels) = platform_conditions.get(&cond_name) {
                // bison's `case "$host_os" in mingw*) AC_LIBOBJ([windows-once]) ;; esac` in gl_INIT:
                // the older gnulib's spelling of a platform arm.
                for label in labels {
                    platform_srcs.entry(label.clone()).or_default().push(path.clone());
                }
                continue;
            }
            if let Some(condition) = src_conditions.get(&cond_name) {
                if condition == "1" {
                    push_plain(&mut plain_srcs, &path);
                } else {
                    conditional_srcs.insert(path, cond_name);
                }
            } else if source
                .module
                .as_ref()
                .filter(|m| !m.is_empty())
                .is_some_and(|m| state.gnulib_packages.contains_key(&format!("gnulib/m4/{m}")))
            {
                // Older gnulib-tool output: the AC_LIBOBJ is inside the ported macro.
                // gnulib's rule for a replacement is `HAVE_X = 0 || REPLACE_X = 1`
                // over the header's substitutions, which the ports provide; a
                // source outside that rule (vasnprintf.c, compiled whenever the
                // module is used) is the project's decision, unless another source
                // includes it textually (regex.c reads regcomp.c).
                let fn_upper = source_upper(&source.path);
                // A subst that is also a define of another check (HAVE_VASPRINTF)
                // is named by its cache name, as the rules require.
                let result_name = |name: &str| -> String {
                    if state.port_ambiguous.contains(name) {
                        format!("ac_cv_subst_{name}")
                    } else {
                        name.to_string()
                    }
                };
                // The port may track HAVE_<X> as an M4 variable rather than a subst (obstack):
                // a result either way.
                let provided = |name: &str| state.port_substs.contains(name) || state.port_variables.contains(name);
                let replace = format!("REPLACE_{fn_upper}");
                let have = format!("HAVE_{fn_upper}");
                let mut parts: Vec<String> = Vec::new();
                if provided(&replace) {
                    parts.push(format!("{}==1", result_name(&replace)));
                }
                if provided(&have) {
                    parts.push(match probe_of(&have, state) {
                        Some(probe) => format!("!{probe}"),
                        None => format!("{}==0", result_name(&have)),
                    });
                }
                if !parts.is_empty() {
                    let expr = parts.join(" || ");
                    src_conditions.insert(cond_name.clone(), expr.clone());
                    state.src_condition_exprs.insert(cond_name.clone(), expr.clone());
                    conditional_srcs.insert(path, cond_name);
                    notes.push(format!(
                        "{}: EXTRA source of module {}, compiled when {expr} (gnulib's replacement rule)",
                        source.path,
                        opt_str(&source.module)
                    ));
                } else {
                    extra_unknown.push((path, source, cond_name));
                }
            } else {
                notes.push(format!(
                    "{}: EXTRA source without an AC_LIBOBJ condition; left out",
                    source.path
                ));
            }
        } else {
            push_plain(&mut plain_srcs, &path);
        }
    }
    Ok((
        conditional_srcs,
        platform_srcs,
        excluded_srcs,
        extra_unknown,
        plain_srcs,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Rule;

    fn s(text: &str) -> String {
        text.to_string()
    }

    fn set(items: &[&str]) -> IndexSet<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn names(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn pairs(items: &[(&str, &str)]) -> IndexMap<String, String> {
        items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn decisions_text(text: &str) -> Decisions {
        Decisions::from_text(text, "<decisions>").unwrap()
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// `tests/helpers.py`'s `rules_by_name`.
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

    /// `tests/helpers.py`'s `as_raw`.
    fn as_raw(value: &AttrValue) -> &Raw {
        match value {
            AttrValue::Raw(raw) => raw,
            other => panic!("{other:?}"),
        }
    }

    fn assign_named<'a>(package: &'a Package, name: &str) -> &'a Assign {
        package
            .after
            .iter()
            .find_map(|statement| match statement {
                Statement::Assign(assign) if assign.name == name => Some(assign),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no assignment {name}"))
    }

    fn source(path: &str, condition: Option<&str>) -> gnulibmk::Source {
        gnulibmk::Source {
            path: path.to_string(),
            condition: condition.map(str::to_string),
            module: None,
            extra: false,
        }
    }

    fn echo(out: &str, lines: &[&str], condition: Option<&str>, module: Option<&str>) -> gnulibmk::EchoHeader {
        gnulibmk::EchoHeader {
            out: out.to_string(),
            lines: lines.iter().map(|l| l.to_string()).collect(),
            condition: condition.map(str::to_string),
            module: module.map(str::to_string),
        }
    }

    fn m4_var(var: &str, args: &[&str], kwargs: &[(&str, &str)], comment: &str) -> CheckItem {
        let mut call = Call::new("checks.M4_VARIABLE").arg(var);
        for arg in args {
            call = call.arg(*arg);
        }
        for (key, value) in kwargs {
            call = call.kwarg(*key, *value);
        }
        call.comments = vec![comment.to_string()];
        CheckItem::Call(call)
    }

    #[test]
    fn test_template_indicators() {
        // The @GNULIB_X@ a wrapper template reads, for the ones no port defaults.
        let tmp = tempfile::tempdir().unwrap();
        let template = tmp.path().join("stdio.in.h");
        fs::write(
            &template,
            "#if @GNULIB_VAPRINTF@\n#endif\n#if @GNULIB_PRINTF@ || @HAVE_DECL_X@\n",
        )
        .unwrap();
        assert_eq!(
            template_indicators(&[template, tmp.path().join("missing.in.h")]).unwrap(),
            names(&["GNULIB_VAPRINTF", "GNULIB_PRINTF"])
        );
    }

    #[test]
    fn test_template_variables_and_placeholders() {
        let tmp = tempfile::tempdir().unwrap();
        let template = tmp.path().join("stdio.in.h");
        fs::write(
            &template,
            "#if @GNULIB_VAPRINTF@\n#endif\n#if @GNULIB_PRINTF@ || @HAVE_DECL_X@ || @REPLACE_Y@ || @GL_STDC_Z@\n\
             @NEXT_STDIO_H@ @lower@\n",
        )
        .unwrap();
        let templates = [template, tmp.path().join("missing.in.h")];
        assert_eq!(
            template_variables(&templates).unwrap(),
            names(&["HAVE_DECL_X", "REPLACE_Y"])
        );
        assert_eq!(
            template_placeholders(&templates).unwrap(),
            names(&[
                "HAVE_DECL_X",
                "GL_STDC_Z",
                "REPLACE_Y",
                "GNULIB_PRINTF",
                "GNULIB_VAPRINTF",
                "NEXT_STDIO_H"
            ])
        );
        assert_eq!(
            template_indicators(&templates).unwrap(),
            names(&["GNULIB_VAPRINTF", "GL_STDC_Z", "GNULIB_PRINTF"])
        );
    }

    #[test]
    fn test_literal_sed_substs() {
        // gnulib.mk's `@''GUARD_PREFIX''@|GL` is a literal, not a configure variable.
        let text = "\t  -e 's|@''GUARD_PREFIX''@|GL|g' \\\n\t  -e 's|@''HAVE_STDDEF_H''@|$(HAVE_STDDEF_H)|g' \\\n\
                    \t  -e 's|@''GUARD_PREFIX''@|GL|g'\n";
        assert_eq!(literal_sed_substs(text), pairs(&[("GUARD_PREFIX", "GL")]));
        assert_eq!(
            literal_sed_substs(
                "-e 's|@''A''@|x|g' -e 's|@''A''@|y|g' -e 's|@''B''@|$(B)|g' -e 's|@''C''@|a/b.c-d_e|g'"
            ),
            pairs(&[("A", "x"), ("C", "a/b.c-d_e")])
        );
    }

    #[test]
    fn test_gnulib_names_header_variables_and_ambiguous_substs() {
        let state = ProjectState {
            port_ambiguous: set(&["HAVE_X"]),
            port_probes: IndexMap::from([(s("HAVE_Y"), s("ac_cv_func_y"))]),
            ..Default::default()
        };
        let spell = gnulib_names(&state);
        let generated = Cond::eq("GL_GENERATE_ERRNO_H", "true");
        assert_eq!(spell(&Cond::truthy("ERRNO_H")), generated);
        assert_eq!(spell(&Cond::eq("ERRNO_H", "")), df::neg(generated.clone()));
        assert_eq!(spell(&Cond::eq_by_value("ERRNO_H", "errno.h")), generated);
        assert_eq!(spell(&Cond::glob("ERRNO_H", "x*")), Cond::glob("ERRNO_H", "x*"));
        assert_eq!(spell(&Cond::truthy("HAVE_FOO_H")), Cond::truthy("HAVE_FOO_H"));
        assert_eq!(spell(&Cond::truthy("HAVE_X")), Cond::truthy("ac_cv_subst_HAVE_X"));
        assert_eq!(
            spell(&Cond::glob("HAVE_X", "y*")),
            Cond::glob("ac_cv_subst_HAVE_X", "y*")
        );
        // The by_value flag does not survive the respelling (the Python's `df.Eq(name, a.value)`).
        assert_eq!(
            spell(&Cond::eq_by_value("HAVE_X", "yes")),
            Cond::eq("ac_cv_subst_HAVE_X", "yes")
        );
        assert_eq!(
            spell(&Cond::eq_by_value("HAVE_Y", "yes")),
            Cond::eq_by_value("HAVE_Y", "yes")
        );
        assert_eq!(
            spell(&df::conj([
                Cond::truthy("ERRNO_H"),
                df::neg(Cond::eq_by_value("HAVE_Y", "0")),
                Cond::host_os(&["mingw*"]),
            ])),
            df::conj([
                Cond::eq("GL_GENERATE_ERRNO_H", "true"),
                Cond::truthy("ac_cv_func_y"),
                Cond::host_os(&["mingw*"]),
            ])
        );
    }

    #[test]
    fn test_gnulib_else_branch_source() {
        // gnulib.mk's `if GL_COND_OBJ_X ... else ... endif` (m4's localename-unsafe.c): the else
        // branch's source compiles under the negation of the conditional.
        let mut state = ProjectState {
            port_probes: IndexMap::from([(s("HAVE_X"), s("ac_cv_func_x"))]),
            ..Default::default()
        };
        state.src_conditions = IndexMap::from([(s("GL_COND_OBJ_LIMITED"), vec![Cond::eq_by_value("HAVE_X", "0")])]);
        let negated = lower::expression(&gnulib_names(&state)(&df::neg(df::disj(
            state.src_conditions["GL_COND_OBJ_LIMITED"].iter().cloned(),
        ))));
        assert_eq!(negated.expr.as_deref(), Some("ac_cv_func_x"));
    }

    #[test]
    fn test_header_variables() {
        let state = ProjectState {
            header_conditions: IndexMap::from([
                (
                    s("GL_GENERATE_TEXTSTYLE_H"),
                    Cond::Unknown {
                        text: s("test -n \"$x\""),
                    },
                ),
                (s("GL_GENERATE_ERRNO_H"), df::neg(Cond::truthy("ac_cv_header_errno_h"))),
                (s("GL_GENERATE_SELF_H"), Cond::eq_by_value("GL_GENERATE_SELF_H", "true")),
                (s("GL_GENERATE_ALWAYS_H"), Cond::TRUE),
            ]),
            ..Default::default()
        };
        let mut main = Target::new("autoconf");
        let notes = header_variables(&mut main, &state, None, &[]);
        assert_eq!(
            notes,
            vec![
                "GL_GENERATE_ALWAYS_H: gl_CONDITIONAL_HEADER's condition cannot be expressed (always); set to true \
                 (the header is generated)",
                "GL_GENERATE_SELF_H: gl_CONDITIONAL_HEADER's condition cannot be expressed (GL_GENERATE_SELF_H==true); \
                 set to true (the header is generated)",
                "GL_GENERATE_TEXTSTYLE_H: gl_CONDITIONAL_HEADER's condition cannot be expressed (test -n \"$x\"); set \
                 to true (the header is generated)",
            ]
        );
        assert_eq!(
            main.checks,
            vec![
                m4_var(
                    "GL_GENERATE_ALWAYS_H",
                    &["true"],
                    &[],
                    "gl_CONDITIONAL_HEADER: GL_GENERATE_ALWAYS_H; its condition (always) cannot be expressed, so the \
                     header is generated (the optional library is absent)."
                ),
                m4_var(
                    "GL_GENERATE_ERRNO_H",
                    &[],
                    &[
                        ("condition", "!ac_cv_header_errno_h"),
                        ("if_true", "true"),
                        ("if_false", "false")
                    ],
                    "gl_CONDITIONAL_HEADER: GL_GENERATE_ERRNO_H from gl_INIT's inline module code."
                ),
                m4_var(
                    "GL_GENERATE_SELF_H",
                    &["true"],
                    &[],
                    "gl_CONDITIONAL_HEADER: GL_GENERATE_SELF_H; its condition (GL_GENERATE_SELF_H==true) cannot be \
                     expressed, so the header is generated (the optional library is absent)."
                ),
                m4_var(
                    "GL_GENERATE_TEXTSTYLE_H",
                    &["true"],
                    &[],
                    "gl_CONDITIONAL_HEADER: GL_GENERATE_TEXTSTYLE_H; its condition (test -n \"$x\") cannot be \
                     expressed, so the header is generated (the optional library is absent)."
                ),
            ]
        );
    }

    #[test]
    fn test_prefix_shared_names() {
        let mut items = vec![
            Statement::Assign(Assign::new(
                "SRC_CONDITIONS",
                AttrValue::Dict(IndexMap::from([(
                    s("a"),
                    AttrValue::Raw(Raw::new("GNULIB_COND_HDR_STEMS + GL_INLINES")),
                )])),
            )),
            Statement::Assign(Assign::new(
                "OTHER",
                AttrValue::List(vec![
                    AttrValue::Raw(Raw::new("GL_SUBSTITUTIONS")),
                    AttrValue::Str(s("GL_SUBSTITUTIONS")),
                    AttrValue::Int(1),
                ]),
            )),
            Statement::Raw(Raw::new(
                "GL_INLINES | GNULIB_COND_HDR_INLINES.get(stem, {}) SRC_CONDITIONSX XSRC_CONDITIONS",
            )),
            Statement::Rule(rule(
                "autoconf_srcs",
                "x",
                IndexMap::from([
                    (s("srcs"), AttrValue::Raw(Raw::new("SRC_CONDITIONS[name]"))),
                    (s("deps"), AttrValue::strings([":autoconf"])),
                    (
                        s("d"),
                        AttrValue::Dict(IndexMap::from([(s("k"), AttrValue::Raw(Raw::new("GL_INLINES")))])),
                    ),
                ]),
                &[],
                None,
            )),
        ];
        prefix_shared_names(&mut items, "GNUPAPER_");
        let expected = vec![
            Statement::Assign(Assign::new(
                "GNUPAPER_SRC_CONDITIONS",
                AttrValue::Dict(IndexMap::from([(
                    s("a"),
                    AttrValue::Raw(Raw::new("GNUPAPER_GNULIB_COND_HDR_STEMS + GNUPAPER_GL_INLINES")),
                )])),
            )),
            Statement::Assign(Assign::new(
                "OTHER",
                AttrValue::List(vec![
                    AttrValue::Raw(Raw::new("GNUPAPER_GL_SUBSTITUTIONS")),
                    AttrValue::Str(s("GL_SUBSTITUTIONS")),
                    AttrValue::Int(1),
                ]),
            )),
            Statement::Raw(Raw::new(
                "GNUPAPER_GL_INLINES | GNUPAPER_GNULIB_COND_HDR_INLINES.get(stem, {}) SRC_CONDITIONSX \
                 XSRC_CONDITIONS",
            )),
            Statement::Rule(rule(
                "autoconf_srcs",
                "x",
                IndexMap::from([
                    (s("srcs"), AttrValue::Raw(Raw::new("GNUPAPER_SRC_CONDITIONS[name]"))),
                    (s("deps"), AttrValue::strings([":autoconf"])),
                    (
                        s("d"),
                        AttrValue::Dict(IndexMap::from([(
                            s("k"),
                            AttrValue::Raw(Raw::new("GNUPAPER_GL_INLINES")),
                        )])),
                    ),
                ]),
                &[],
                None,
            )),
        ];
        assert_eq!(items, expected);
    }

    #[test]
    fn test_echo_wrapper_headers() {
        let mk = gnulibmk::Makefile {
            echo_headers: vec![
                echo(
                    "lib/gmp.h",
                    &["#include \"mini-gmp.h\""],
                    Some("GL_GENERATE_GMP_H && GL_GENERATE_MINI_GMP_H"),
                    Some("gmp"),
                ),
                echo(
                    "lib/gmp.h",
                    &["#include <gmp/gmp.h>"],
                    Some("GL_GENERATE_GMP_H && GL_GENERATE_GMP_GMP_H"),
                    Some("gmp"),
                ),
                echo("lib/other.h", &["x"], None, None),
                echo("lib/third.h", &["y"], Some("A && B"), None),
                echo("lib/third.h", &["z"], Some("A && C"), None),
                echo(
                    "lib/sys/alone.h",
                    &["w"],
                    Some("GL_GENERATE_SYS_ALONE_H"),
                    Some("alone"),
                ),
            ],
            ..Default::default()
        };
        let mut state = <ProjectState as Default>::default();
        let mut notes: Vec<String> = Vec::new();
        let out = echo_wrapper_headers(&mk, "lib/", &mut state, &mut notes);
        assert_eq!(
            out,
            vec![
                gnulibmk::GeneratedHeader {
                    out: s("gmp.h"),
                    template: s("_echo/gmp.in.h"),
                    condition: Some(s("GL_GENERATE_GMP_H")),
                    extra_inputs: vec![],
                    module: Some(s("gmp")),
                },
                gnulibmk::GeneratedHeader {
                    out: s("sys/alone.h"),
                    template: s("_echo/sys_alone.in.h"),
                    condition: Some(s("GL_GENERATE_SYS_ALONE_H")),
                    extra_inputs: vec![],
                    module: Some(s("alone")),
                },
            ]
        );
        assert_eq!(
            notes,
            vec![
                "lib/gmp.h: written by echo recipes in lib/gnulib.mk; rendered as the template lib/_echo/gmp.in.h",
                "lib/other.h: written by an unconditional echo recipe; not generated",
                "lib/sys/alone.h: written by echo recipes in lib/gnulib.mk; rendered as the template \
                 lib/_echo/sys_alone.in.h",
                "lib/third.h: echo-written header whose rules share no single GL_GENERATE_* conditional (A && B; A \
                 && C); not generated",
            ]
        );
        assert_eq!(
            state.extra_templates,
            pairs(&[
                (
                    "lib/_echo/gmp.in.h",
                    "/* gmp.h, as lib/gnulib.mk writes it: generated under GL_GENERATE_GMP_H, the variant chosen\n   \
                     by the conditionals each rule is under (substituted as the words true / false). */\n#define \
                     _gl_echo_true 1\n#define _gl_echo_false 0\n#if _gl_echo_@GL_GENERATE_MINI_GMP_H@\n#include \
                     \"mini-gmp.h\"\n#endif\n#if _gl_echo_@GL_GENERATE_GMP_GMP_H@\n#include \
                     <gmp/gmp.h>\n#endif\n#undef _gl_echo_true\n#undef _gl_echo_false\n"
                ),
                (
                    "lib/_echo/sys_alone.in.h",
                    "/* sys/alone.h, as lib/gnulib.mk writes it: generated under GL_GENERATE_SYS_ALONE_H, the \
                     variant chosen\n   by the conditionals each rule is under (substituted as the words true / \
                     false). */\n#define _gl_echo_true 1\n#define _gl_echo_false 0\nw\n#undef _gl_echo_true\n#undef \
                     _gl_echo_false\n"
                ),
            ])
        );
        let mut state = <ProjectState as Default>::default();
        let mut notes: Vec<String> = Vec::new();
        let out = echo_wrapper_headers(&mk, "", &mut state, &mut notes);
        assert_eq!(
            out.iter()
                .map(|h| (h.out.as_str(), h.template.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("lib/gmp.h", "_echo/lib_gmp.in.h"),
                ("lib/sys/alone.h", "_echo/lib_sys_alone.in.h")
            ]
        );
        assert_eq!(
            state.extra_templates.keys().collect::<Vec<_>>(),
            vec!["_echo/lib_gmp.in.h", "_echo/lib_sys_alone.in.h"]
        );
    }

    #[test]
    fn test_gnulib_mk_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let work = root.join("work");
        let src = root.join("src");
        for (rel, text) in [
            (
                "work/m4/gnulib-comp.m4",
                "# gnulib-tool --makefile-name=Makefile.gnulib\n  gl_source_base='libgnu'\n",
            ),
            ("work/src/m4/gnulib-comp.m4", "  gl_source_base='src/libgnu'\n"),
            ("work/m4/other.m4", ""),
            ("work/m4/nobase-gnulib-comp.m4", ""),
            ("src/libgnu/Makefile.gnulib", ""),
            ("src/libgnu/gnulib.mk", ""),
            ("src/src/libgnu/Makefile.am", ""),
            ("src/lib/gnulib.mk", ""),
        ] {
            write(&root.join(rel), text);
        }
        let expansion = |m4_files: &[&str]| Expansion {
            work_dir: work.clone(),
            expanded: work.join("expanded.sh"),
            configure_ac: work.join("configure.ac"),
            aclocal_m4: None,
            m4_files: m4_files.iter().map(|f| f.to_string()).collect(),
            aclocal_log: String::new(),
            autom4te_log: String::new(),
            warnings: Vec::new(),
            autoheader_template: None,
        };
        let relative = |paths: Vec<PathBuf>| -> Vec<String> {
            paths.iter().map(|p| posix(p.strip_prefix(&src).unwrap())).collect()
        };
        let found = gnulib_mk_paths(
            &src,
            &expansion(&[
                "m4/gnulib-comp.m4",
                "m4/other.m4",
                "src/m4/gnulib-comp.m4",
                "m4/missing/gnulib-comp.m4",
            ]),
        )
        .unwrap();
        assert_eq!(
            relative(found),
            vec!["libgnu/Makefile.gnulib", "src/libgnu/Makefile.am"]
        );
        let found = gnulib_mk_paths(&src, &expansion(&["m4/other.m4"])).unwrap();
        assert_eq!(relative(found), vec!["lib/gnulib.mk"]);
        fs::remove_file(src.join("lib/gnulib.mk")).unwrap();
        assert!(gnulib_mk_paths(&src, &expansion(&["m4/other.m4"])).unwrap().is_empty());
    }

    #[test]
    fn test_apply_src_decision() {
        let mut decisions = decisions_text(
            "DECISIONS = {\"src_condition:A\": ALWAYS, \"src_condition:B\": NEVER, \"src_condition:C\": \"X==1\"}",
        );
        let mut table: IndexMap<String, String> = IndexMap::new();
        let mut state = <ProjectState as Default>::default();
        let applied: Vec<String> = ["A", "B", "C"]
            .iter()
            .map(|key| {
                let decision = decisions
                    .optional(&format!("src_condition:{key}"), "src_condition")
                    .unwrap()
                    .unwrap();
                apply_src_decision(&decision, key, &mut table, &mut state)
            })
            .collect();
        assert_eq!(applied, vec!["ALWAYS", "NEVER", "X==1"]);
        assert_eq!(table, pairs(&[("A", "1"), ("B", "0"), ("C", "X==1")]));
        assert_eq!(state.src_condition_exprs, pairs(&[("C", "X==1")]));
    }

    #[test]
    fn test_wrapper_header_appended_input() {
        // gnulib's assert.h is assembled from assert.in.h and then verify.h through a sed: the
        // second file becomes an autoconf_hdr rendering it with the sed as substitutions, spliced
        // into the wrapper at the template's closing comment through GNULIB_COND_HDR_INLINES.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            &root.join("lib/assert.in.h"),
            "#@INCLUDE_NEXT@ @NEXT_ASSERT_H@\n\n/* The definition of static_assert is copied here.  */\n",
        );
        write(
            &root.join("lib/verify.h"),
            "#ifndef _GL_VERIFY_H\n#define _GL_VERIFY_H\n#ifdef _GL_STATIC_ASSERT_H\n# define _Static_assert(...) \
             _GL_VERIFY (__VA_ARGS__, \"failed\", -)\n#endif\ntemplate <int w> struct _gl_verify_type {};\n/* \
             @assert.h omit start@  */\n#define verify(R) _GL_VERIFY (R, \"verify\", -)\n/* @assert.h omit end@  \
             */\n#endif\n",
        );
        write(&root.join("lib/alloca.in.h"), "#if @HAVE_ALLOCA_H@\n#endif\n");
        let mk_text = "noinst_LIBRARIES += libgnu.a\nlibgnu_a_SOURCES = x.c\nif GL_GENERATE_ALLOCA_H\nalloca.h: \
                       alloca.in.h $(top_builddir)/config.status\n\t$(gl_V_at)$(SED_HEADER_STDOUT) -e \
                       's|@''HAVE_ALLOCA_H''@|$(HAVE_ALLOCA_H)|g' $(srcdir)/alloca.in.h > $@-t\n\t$(AM_V_at)mv $@-t \
                       $@\nendif\nif GL_GENERATE_ASSERT_H\nassert.h: assert.in.h verify.h \
                       $(top_builddir)/config.status\n\t$(gl_V_at){ $(SED_HEADER_STDOUT) \\\n\t      -e \
                       's|@''NEXT_ASSERT_H''@|$(NEXT_ASSERT_H)|g' \\\n\t      < $(srcdir)/assert.in.h && \\\n\t  sed \
                       -e '/@assert.h omit start@/,/@assert.h omit end@/d' \\\n\t      -e \
                       's|_gl_verify|_gl_static_assert|g' \\\n\t      -e 's|_GL_VERIFY|_GL_STATIC_ASSERT|g' \\\n\t      \
                       -e 's|_GL\\(_STATIC_ASSERT_H\\)|_GL_M4\\1|g' \\\n\t      < $(srcdir)/verify.h; \\\n\t} > \
                       $@-t\n\t$(AM_V_at)mv $@-t $@\nendif\n";
        let mk = gnulibmk::parse(mk_text);
        assert_eq!(
            mk.headers
                .iter()
                .map(|h| (h.out.as_str(), h.extra_inputs.clone()))
                .collect::<Vec<_>>(),
            vec![("alloca.h", vec![]), ("assert.h", vec![s("verify.h")])]
        );
        let render = |mk_text: &str| -> (Package, Vec<String>) {
            let mut package = Package::new("", "");
            let mut notes: Vec<String> = Vec::new();
            let mut state = <ProjectState as Default>::default();
            wrapper_header_rules(
                &mut package,
                &gnulibmk::parse(mk_text),
                &root.join("lib/gnulib.mk"),
                root,
                "lib/",
                "gnu",
                "GNU",
                &mut state,
                &mut notes,
            )
            .unwrap();
            (package, notes)
        };
        let (package, notes) = render(mk_text);
        assert!(notes.is_empty(), "{notes:?}");
        let rules = rules_by_name(&package);
        let half = &rules["lib_assert_h_verify"];
        assert_eq!(half.kind, "autoconf_hdr");
        let expected: IndexMap<String, AttrValue> = IndexMap::from([
            (s("out"), AttrValue::Str(s("_gnulib_cond/assert-verify.h"))),
            (s("mode"), AttrValue::Str(s("subst"))),
            (
                s("substitutions"),
                str_dict(&pairs(&[
                    ("#define _GL_VERIFY_H", "#define _GL_M4_STATIC_ASSERT_H"),
                    ("#ifndef _GL_VERIFY_H", "#ifndef _GL_M4_STATIC_ASSERT_H"),
                    ("/* @assert.h omit end@  */", "#endif /* @assert.h omit end@  */"),
                    ("/* @assert.h omit start@  */", "#if 0 /* @assert.h omit start@  */"),
                    ("_GL_STATIC_ASSERT_H", "_GL_M4_STATIC_ASSERT_H"),
                    ("_GL_VERIFY", "_GL_STATIC_ASSERT"),
                    ("_gl_verify", "_gl_static_assert"),
                ])),
            ),
            (s("template"), AttrValue::Str(s("lib/verify.h"))),
            (s("deps"), AttrValue::strings([":autoconf"])),
        ]);
        assert_eq!(half.attrs, expected);
        let inlines = assign_named(&package, "GNULIB_COND_HDR_INLINES");
        assert_eq!(
            inlines.value,
            AttrValue::Dict(IndexMap::from([(
                s("assert"),
                str_dict(&pairs(&[(
                    "/* The definition of static_assert is copied here.  */",
                    ":lib_assert_h_verify"
                )])),
            )]))
        );
        let comprehension = package
            .after
            .iter()
            .position(|st| matches!(st, Statement::Raw(raw) if raw.text.contains("_h_processed")))
            .unwrap();
        if let Statement::Raw(raw) = &package.after[comprehension] {
            assert!(raw.text.contains("inlines = GNULIB_COND_HDR_INLINES.get(stem, {}),"));
        }
        // The half is a rule of its own, before the comprehension that splices it.
        let half_at = package
            .after
            .iter()
            .position(|st| matches!(st, Statement::Rule(rule) if rule == half))
            .unwrap();
        assert!(half_at < comprehension);

        // A non-recursive gnulib.mk reads the inputs as `$(top_srcdir)/lib/verify.h`.
        let (package, _notes) = render(&mk_text.replace("$(srcdir)/verify.h", "$(top_srcdir)/lib/verify.h"));
        assert_eq!(
            rules_by_name(&package)["lib_assert_h_verify"].attrs["template"],
            AttrValue::Str(s("lib/verify.h"))
        );

        // A recipe that is not a sed (cat) is noted and the wrapper keeps the template alone.
        let (package, notes) =
            render(&mk_text.replace("sed -e '/@assert.h omit start@/,/@assert.h omit end@/d'", "cat"));
        assert_eq!(
            notes,
            vec![
                "lib/assert.h: also assembled from lib/verify.h, left out: its recipe is not a sed the converter \
                 follows"
            ]
        );
        assert!(!rules_by_name(&package).contains_key("lib_assert_h_verify"));
        assert!(
            !package
                .after
                .iter()
                .any(|st| matches!(st, Statement::Assign(a) if a.name == "GNULIB_COND_HDR_INLINES"))
        );
    }

    #[test]
    fn test_src_condition_overrides_derived_gnulib_condition() {
        // A `src_condition:` decision for a condition gl_INIT derived (bison's chdir-long.c, grub's
        // windows-*.c) overrides it: NEVER leaves the sources out with a note and keeps the name out of
        // the table, ALWAYS makes them plain, an expression replaces the derived one and its negation
        // serves the gnulib.mk `else` arm; the verror heuristic's GL_COND_OBJ_ERROR is overridable too.
        let tmp = tempfile::tempdir().unwrap();
        let mut state = ProjectState {
            src_conditions: IndexMap::from([
                (s("GL_COND_OBJ_A"), vec![df::neg(Cond::truthy("ac_cv_func_a"))]),
                (s("GL_COND_OBJ_B"), vec![df::neg(Cond::truthy("ac_cv_func_b"))]),
                (s("GL_COND_OBJ_C"), vec![df::neg(Cond::truthy("ac_cv_func_c"))]),
                (s("GL_COND_OBJ_D"), vec![df::neg(Cond::truthy("ac_cv_func_d"))]),
                (s("GL_COND_OBJ_ERROR"), vec![df::neg(Cond::truthy("ac_cv_func_error"))]),
            ]),
            ..Default::default()
        };
        let library = gnulibmk::Library {
            name: s("libgnu_a"),
            archive: s("libgnu.a"),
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
            libadd: vec![],
            installed: false,
            include_prefix: None,
        };
        let mut decisions = decisions_text(
            "DECISIONS = {\n    \"src_condition:GL_COND_OBJ_A\": NEVER,\n    \"src_condition:GL_COND_OBJ_B\": \
             ALWAYS,\n    \"src_condition:GL_COND_OBJ_C\": \"REPLACE_C!=0\",\n    \
             \"src_condition:GL_COND_OBJ_ERROR\": \"!ac_cv_func_error\",\n}",
        );
        let mut notes: Vec<String> = Vec::new();
        let mk_path = tmp.path().join("lib/gnulib.mk");
        let (mut table, mut platforms, mut exceptions) = condition_table(
            &library,
            tmp.path(),
            &mut state,
            &mut notes,
            &mut decisions,
            &mk_path,
            "",
        )
        .unwrap();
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
        assert!(notes.contains(&s("GL_COND_OBJ_A: condition decided NEVER (gl_INIT's: !ac_cv_func_a)")));
        assert!(notes.contains(&s(
            "GL_COND_OBJ_C: condition decided REPLACE_C!=0 (gl_INIT's: !ac_cv_func_c)"
        )));
        let (conditional, platform_srcs, excluded, extra, plain) = classify_sources(
            &library,
            tmp.path(),
            "lib/",
            &mut state,
            &mut notes,
            &mut decisions,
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
        assert_eq!(plain, vec!["lib/a-else.c", "lib/b.c", "lib/verror.c"]);
        assert!(platform_srcs.is_empty() && excluded.is_empty() && extra.is_empty());
        assert!(notes.contains(&s("a.c: left out (src_condition:GL_COND_OBJ_A is NEVER)")));
        assert!(decisions.unused().is_empty());
    }

    #[test]
    fn test_extra_libobj_source_decided_conditional_reaches_the_rendered_table() {
        // coreutils' asprintf.c: an EXTRA source whose AC_LIBOBJ sits inside a ported macro and whose
        // HAVE_/REPLACE_ substs the port does not spell is a `src_condition:` decision.  Decided as an
        // expression it joins SRC_CONDITIONS and the conditional-sources rule; once those literals were
        // rendered before the decision was read, the source silently disappeared while the decision
        // counted as used (seq failed to link rpl_asprintf on macOS).
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        for name in ["asprintf.c", "vasprintf.c", "dummy.c"] {
            write(&lib.join(name), "");
        }
        write(&lib.join("Makefile.am"), "include gnulib.mk\n");
        write(
            &lib.join("gnulib.mk"),
            "noinst_LIBRARIES += libgnu.a\nlibgnu_a_SOURCES =\nEXTRA_libgnu_a_SOURCES =\n\n## begin gnulib module \
             dummy\nlibgnu_a_SOURCES += dummy.c\n## end   gnulib module dummy\n\n## begin gnulib module \
             vasprintf\nEXTRA_DIST += asprintf.c vasprintf.c\nEXTRA_libgnu_a_SOURCES += asprintf.c vasprintf.c\n## \
             end   gnulib module vasprintf\n",
        );
        let emit = |decisions: &mut Decisions| -> (Package, Vec<String>) {
            let mut package = Package::new("", "");
            let mut state = ProjectState {
                gnulib_packages: ["gnulib/m4/vasprintf", "gnulib/m4/dummy"]
                    .iter()
                    .map(|p| (p.to_string(), format!("@rules_cc_autoconf//{p}")))
                    .collect(),
                ..Default::default()
            };
            let mut notes: Vec<String> = Vec::new();
            emit_gnulib_library(
                &mut package,
                &lib.join("gnulib.mk"),
                tmp.path(),
                &mut state,
                &[s("config")],
                &mut notes,
                decisions,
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
            assert!(asked.pending.contains_key(key), "{key}: {:?}", asked.pending.keys());
        }
        let mut decided = decisions_text(
            "DECISIONS = {\"src_condition:GL_COND_OBJ_ASPRINTF\": \"REPLACE_VASPRINTF==1\", \
             \"src_condition:GL_COND_OBJ_VASPRINTF\": NEVER}",
        );
        let (package, notes) = emit(&mut decided);
        assert!(
            notes
                .iter()
                .any(|n| n.contains("vasprintf.c") && n.contains("left out"))
        );
        let table = assign_named(&package, "SRC_CONDITIONS");
        assert_eq!(
            table.value,
            str_dict(&pairs(&[("GL_COND_OBJ_ASPRINTF", "REPLACE_VASPRINTF==1")]))
        );
        let conditional = package
            .after
            .iter()
            .find_map(|st| match st {
                Statement::Rule(rule) if rule.kind == "autoconf_srcs" => Some(rule),
                _ => None,
            })
            .unwrap();
        let srcs = &as_raw(&conditional.attrs["srcs"]).text;
        assert!(srcs.contains("\"lib/asprintf.c\": \"GL_COND_OBJ_ASPRINTF\""), "{srcs}");
        assert!(!srcs.contains("lib/vasprintf.c"));
        assert!(decided.unused().is_empty());
    }
}
