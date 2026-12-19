//! Index of the hand-written ports: which macro lives in which target.
//!
//! Built from the BUILD files of `//gnulib/m4/*`, `//autoconf/macros/*` and
//! `//gnulib/macros/*`.  Each gnulib package's docstring names the upstream m4
//! file it ports, so a macro is resolved by its *definition file* first and by
//! name second (`gl_HEADER_ERRNO_H` is defined in errno_h.m4 and ported in
//! `//gnulib/m4/errno_h`; target names are not unique across packages, so a
//! name alone does not identify a port).
//!
//! `index.toml` next to this module is a snapshot of the scan (regenerate with
//! `bazel run //tools/convert:update_index`), used where the checkout is not
//! available: tests and `bazel run` from an exported binary.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fmt::Write as _;
use std::marker::PhantomData;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::{Captures, Regex};
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};

/// A pattern of this module: every one is a literal the tests exercise.
fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the patterns of this module are literals")
}

static BLOB_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"https://github\.com/coreutils/gnulib/blob/[0-9a-f]+/m4/([^\s"']+)"#));
// `name = "..."` of a rule call at column 0 (`autoconf(`, `alias(`...); the
// `name = ` of a check inside a rule is indented and is not a target.
static NAME_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?m)^[A-Za-z_][A-Za-z0-9_]*\(\s*name\s*=\s*"([^"]+)""#));
// `checks.AC_SUBST("HAVE_X", ...)`: the substitutions a port provides.  A
// project's conditions over such a variable must name its subst result
// (`ac_cv_subst_HAVE_X`) when a define of the same name exists as well.
// `AC_SUBST("X", ...)` and the `subst = "X"` of a probe (gl_SCHED_H's HAVE_STRUCT_SCHED_PARAM).
static SUBST_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?:\bsubst\s*=\s*|\bAC_SUBST\(\s*)"([A-Za-z_][A-Za-z0-9_]*)""#));
// The defines a port's checks produce: explicit (`define = "HAVE_X"`,
// `AC_DEFINE("X"`) and the HAVE_* / HAVE_DECL_* of the list macros.
static DEFINE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?:\bdefine\s*=\s*|\bAC_DEFINE(?:_UNQUOTED)?\(\s*)"([A-Za-z_][A-Za-z0-9_]*)""#));
// `checks.AC_SUBST("GL_X_TRUE", condition = "gl_cv_x", ...)`: the port's
// spelling of an automake conditional; the condition is what gnulib.mk's
// `if GL_X` means in the rules' terms.
static AM_CONDITIONAL_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?s)\bAC_SUBST\(\s*"([A-Za-z_][A-Za-z0-9_]*)_TRUE",\s*condition\s*=\s*"([^"]+)""#));
static PORT_DEP_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r#""(?:@rules_cc_autoconf)?//((?:gnulib/m4|autoconf/macros|gnulib/macros)/[A-Za-z0-9_.+-]+)(?::[^"]*)?""#)
});
// A top-level rule of a port's BUILD file, and the pieces of it a target's own results are read
// from: its name, the port labels it names and the targets of its own package it names.
static RULE_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?sm)^[A-Za-z_][A-Za-z0-9_]*\(\n(.*?)^\)"));
static RULE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?m)^    name = "([^"]+)","#));
static PORT_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r#""(?:@rules_cc_autoconf)?//((?:gnulib/m4|autoconf/macros|gnulib/macros)/[A-Za-z0-9_.+-]+)(?::([^"]*))?""#)
});
static LOCAL_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"":([A-Za-z0-9_.+-]+)""#));
static SELECT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\bselect\("));
// An `autoconf_defaults(...)` rule: its `substs` / `variables` / `defines`
// dicts hold literal defaults a probe may override, kept apart from the
// results the port's checks produce.
static DEFAULTS_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?sm)^autoconf_defaults\(\n(.*?)^\)"));
static DEFAULTS_ATTR_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^    (substs|variables|defines) = "));
static ATTR_LINE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^    [a-z_]+ = "));
static DICT_KEY_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"^\s+"([A-Za-z_][A-Za-z0-9_]*)": "#));
static VARIABLE_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"\bM4_VARIABLE\(\s*"([A-Za-z_][A-Za-z0-9_]*)""#));
// `name = "gl_cv_x"` of a check (indented inside a rule's `checks`): the cache
// variables a port's probes record, which gnulib.mk conditions may read.
static CHECK_NAME_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?m)^ {8,}name = "([A-Za-z_][A-Za-z0-9_]*)","#));
// `checks.AC_CHECK_TYPE("gid_t")`: a singular check names its cache variable implicitly
// (`ac_cv_type_gid_t`), as the list macros do for each subject; a project check of the same
// subject next to the port is a second producer of that result.
static SINGULAR_CHECK_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"\bchecks\.AC_CHECK_(HEADER|FUNC|DECL|TYPE|MEMBER)\(\s*"([^"]+)""#));
static LIST_CHECK_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?s)\b(?:AC_CHECK_(HEADERS|FUNCS|DECLS|TYPES|MEMBERS)(?:_ONCE)?|GL_CHECK_(FUNCS)_(?:ANDROID|MACOS))\(\s*\[([^\]]*)\]",
    )
});
static LIST_ITEM_RE: LazyLock<Regex> = LazyLock::new(|| re(r#""([^"]+)""#));
// `gl_macros.GL_NEXT_HEADERS(["errno.h"])` / `GL_CHECK_NEXT_HEADERS([...])`: two substs per header,
// `NEXT_ERRNO_H` and `NEXT_AS_FIRST_DIRECTIVE_ERRNO_H` (gnulib/macros.bzl), which no literal
// `checks.AC_SUBST("...")` in the BUILD file spells.
static NEXT_HEADERS_RE: LazyLock<Regex> = LazyLock::new(|| re(r"GL_(?:CHECK_)?NEXT_HEADERS\(\s*\[([^\]]*)\]"));
static QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| re(r#""([^"]+)""#));
// A check with `subst = True` defines and substitutes one name: `define = "X"`, the first
// argument of AC_COMPUTE_INT / AC_DEFINE / AC_DEFINE_UNQUOTED (uchar_h's
// `AC_COMPUTE_INT("BITSIZEOF_WCHAR_T", ..., subst = True)`), or the HAVE_* a singular check
// derives (openat's `AC_CHECK_FUNC("openat", define = "HAVE_OPENAT", subst = True)`).
static CHECK_CALL_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\b(?:checks|macros)\.(AC_[A-Z_]+)\("));
static DEFINE_KWARG_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"\bdefine\s*=\s*"([A-Za-z_][A-Za-z0-9_]*)""#));
const NAMED_CHECKS: [&str; 3] = ["AC_COMPUTE_INT", "AC_DEFINE", "AC_DEFINE_UNQUOTED"];
static NEXT_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"GL_NEXT_HEADER\("));
static NAME_KWARG_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"\bname\s*=\s*"([A-Za-z_][A-Za-z0-9_]*)""#));
static SUBST_KWARG_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"\bsubst\s*=\s*(True\b|"([A-Za-z_][A-Za-z0-9_]*)")"#));
// The character classes `cache_name` and `have_name` fold to `_` (translate.cache_var); the
// header spelling of `macro_substs` folds `_` as well.
static NON_IDENT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[^A-Za-z0-9_]"));
static NON_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[^A-Za-z0-9]"));
/// Where `index.toml` sits in the runfiles tree.
pub const SNAPSHOT_RLOCATION: &str = "_main/tools/convert/index.toml";
/// The command that regenerates `index.toml`, named in its header.
pub const UPDATE_COMMAND: &str = "bazel run //tools/convert:update_index";

/// What loading the index can fail with: the snapshot that cannot be located
/// (Python's `FileNotFoundError`), a file that cannot be read, TOML that does
/// not parse or lacks a field.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Neither runfiles nor the source tree hold `index.toml`.
    #[error("Cannot locate {SNAPSHOT_RLOCATION}")]
    SnapshotNotFound,
    /// A BUILD file, directory or the snapshot could not be read.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// The snapshot is not the TOML `from_snapshot` expects.
    #[error("{0}")]
    Toml(#[from] toml::de::Error),
}

/// One package of hand ports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    /// The package path, `gnulib/m4/fstat`.
    pub package: String,
    /// The names of the package's rules (`autoconf(name = ...)`, aliases): the macros it ports.
    pub targets: IndexSet<String>,
    /// AC_SUBST names the package's checks provide.
    pub substs: IndexSet<String>,
    /// config.h names the package's checks provide.
    pub defines: IndexSet<String>,
    /// Automake conditional -> the condition expression the port spells it with.
    pub conditionals: IndexMap<String, String>,
    /// Port packages the BUILD file depends on.
    pub deps: IndexSet<String>,
    /// M4_VARIABLE names the package's checks provide.
    pub variables: IndexSet<String>,
    /// Cache variable names the package's checks record (`ac_cv_lib_error_at_line`).
    pub cache: IndexSet<String>,
    /// Names one check both defines and substitutes (`AC_DEFINE("HAVE_ISWCNTRL", 1, subst = True)`,
    /// `AC_COMPUTE_INT(..., subst = True)`): in `substs` and `defines`, yet one producer, so a condition
    /// names them bare rather than through an `ac_cv_subst_` spelling that no check carries.
    pub dual: IndexSet<String>,
    /// AC_SUBST names the package's autoconf_defaults targets hold (gnulib's `*_H_DEFAULTS`): read
    /// beneath the results, a probe of the name overrides them.
    pub default_substs: IndexSet<String>,
    /// M4 variable names the package's autoconf_defaults targets hold.
    pub default_variables: IndexSet<String>,
    /// Define names the package's autoconf_defaults targets hold.
    pub default_defines: IndexSet<String>,
    /// The HAVE_* name a singular or list check produces -> the cache variable of that probe
    /// (`HAVE_WCWIDTH` -> `ac_cv_func_wcwidth`): a condition over the name is the probe's success,
    /// which no default of the name (`HAVE_WCWIDTH=1` in wchar_h's) can stand in for.
    pub probes: IndexMap<String, String>,
    /// Target name -> the defines its own checks produce on every platform (the ones outside a
    /// `select()`): what a dependent may name in `compile_defines`, where a name without a
    /// result is an analysis error.
    pub target_defines: IndexMap<String, IndexSet<String>>,
    /// Target name -> the port targets it depends on on every platform, as `package:target`.
    pub target_deps: IndexMap<String, IndexSet<String>>,
    /// The upstream m4 file the package ports, `fstat.m4` (gnulib packages only).
    pub m4_file: Option<String>,
    /// The upstream blob URL from the BUILD docstring.
    pub url: Option<String>,
}

impl Port {
    /// A port of `package` with nothing recorded yet (the dataclass defaults).
    pub fn new(package: &str) -> Port {
        Port {
            package: package.to_string(),
            targets: IndexSet::new(),
            substs: IndexSet::new(),
            defines: IndexSet::new(),
            conditionals: IndexMap::new(),
            deps: IndexSet::new(),
            variables: IndexSet::new(),
            cache: IndexSet::new(),
            dual: IndexSet::new(),
            default_substs: IndexSet::new(),
            default_variables: IndexSet::new(),
            default_defines: IndexSet::new(),
            probes: IndexMap::new(),
            target_defines: IndexMap::new(),
            target_deps: IndexMap::new(),
            m4_file: None,
            url: None,
        }
    }

    /// The last component of the package path.
    pub fn basename(&self) -> &str {
        self.package.rsplit('/').next().unwrap_or(&self.package)
    }

    /// The target named after the package (a dependency-only aggregate).
    pub fn aggregator(&self) -> Option<&str> {
        let basename = self.basename();
        if self.targets.contains(basename) {
            Some(basename)
        } else {
            None
        }
    }

    /// The label of `target` in this package; the package label for the aggregator or no target.
    pub fn label(&self, target: Option<&str>) -> String {
        match target {
            None => format!("//{}", self.package),
            Some(target) if target == self.basename() => format!("//{}", self.package),
            Some(target) => format!("//{}:{}", self.package, target),
        }
    }

    /// The shape of `target` for a project that defines the macros `defined` accepts: the target
    /// named `<target>+<macro>[+<macro>...]` whose macros are all defined, the one naming the most
    /// of them when several are.  A port spells an `m4_ifdef([gl_FUNC_FFLUSH_STDIN], [...])` branch
    /// this way (`gl_FUNC_FSEEKO+gl_FUNC_FFLUSH_STDIN`): the branch's results cannot join the plain
    /// target's, which a project without the macro depends on.
    pub fn variant(&self, target: &str, defined: impl Fn(&str) -> bool) -> Option<&str> {
        let mut best: Option<(usize, &str)> = None;
        for candidate in &self.targets {
            let Some(macros) = candidate.strip_prefix(target).and_then(|rest| rest.strip_prefix('+')) else {
                continue;
            };
            let count = macros.split('+').count();
            if !macros.split('+').all(&defined) {
                continue;
            }
            if best.is_none_or(|(most, _)| count > most) {
                best = Some((count, candidate.as_str()));
            }
        }
        best.map(|(_, name)| name)
    }

    /// A `_DEFAULTS` macro of this package: the public `:defaults` target, read through
    /// `default_deps` (reason "defaults"); the aggregator, as an ordinary dependency, where
    /// the package has none (reason "file").
    pub fn defaults_resolution(&self) -> Resolution {
        if self.targets.contains("defaults") {
            return Resolution {
                label: self.label(Some("defaults")),
                package: self.package.clone(),
                target: Some("defaults".to_string()),
                reason: Reason::Defaults,
            };
        }
        Resolution {
            label: self.label(None),
            package: self.package.clone(),
            target: None,
            reason: Reason::File,
        }
    }
}

/// How a name resolved (`Resolution.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// A target of the port of the macro's definition file (or, for `library`, of the one port
    /// naming it).
    Target,
    /// The aggregator of the port of the macro's definition file.
    File,
    /// A `:defaults` target, for default_deps.
    Defaults,
    /// The one port with a target of that name, the file unknown.
    Name,
    /// A `//autoconf/macros/<name>` or `//gnulib/macros/<name>` package.
    MacroPackage,
}

impl Reason {
    /// The Python spelling: "target" | "file" | "defaults" | "name" | "macro-package".
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Target => "target",
            Reason::File => "file",
            Reason::Defaults => "defaults",
            Reason::Name => "name",
            Reason::MacroPackage => "macro-package",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The port target a macro name resolved to (`PortIndex::resolve`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The repository-relative label, `//gnulib/m4/fstat:gl_FUNC_FSTAT`.
    pub label: String,
    /// The port's package path.
    pub package: String,
    /// The target within the package; None for the package aggregator.
    pub target: Option<String>,
    /// How the name resolved: "target" | "file" | "defaults" (a `:defaults` target, for default_deps)
    /// | "name" | "macro-package".
    pub reason: Reason,
}

impl Resolution {
    /// Whether the resolution names the macro's own target rather than an aggregate.
    pub fn exact(&self) -> bool {
        matches!(self.reason, Reason::Target | Reason::MacroPackage)
    }
}

/// A capture group as `re.findall` reports it: the empty string when it did not take part.
fn group<'t>(caps: &Captures<'t>, index: usize) -> &'t str {
    caps.get(index).map_or("", |m| m.as_str())
}

/// The end of the whole match of `caps` (a byte offset, which `call_span` walks from).
fn match_end(caps: &Captures<'_>) -> usize {
    caps.get(0).expect("group 0 is the whole match").end()
}

/// The cache variable prefix of a check kind (`FUNC` -> `ac_cv_func_`).
fn cache_prefix(kind: &str) -> &'static str {
    match kind {
        "HEADER" => "ac_cv_header_",
        "FUNC" => "ac_cv_func_",
        "DECL" => "ac_cv_have_decl_",
        "TYPE" => "ac_cv_type_",
        "MEMBER" => "ac_cv_member_",
        _ => unreachable!("the check-kind alternations of the patterns admit no other kind"),
    }
}

/// The cache variables the singular and list check macros of a BUILD file name implicitly.
fn implicit_cache(text: &str) -> IndexSet<String> {
    let mut out = IndexSet::new();
    for caps in SINGULAR_CHECK_RE.captures_iter(text) {
        if NAME_KWARG_RE.is_match(call_span(text, match_end(&caps))) {
            continue; // named by the check itself (`CHECK_NAME_RE` records it)
        }
        out.insert(format!(
            "{}{}",
            cache_prefix(group(&caps, 1)),
            cache_name(group(&caps, 2))
        ));
    }
    for caps in LIST_CHECK_RE.captures_iter(text) {
        let kind = list_kind(&caps);
        let prefix = cache_prefix(kind.trim_end_matches('S'));
        for item in LIST_ITEM_RE.captures_iter(group(&caps, 3)) {
            out.insert(format!("{prefix}{}", cache_name(group(&item, 1))));
        }
    }
    out
}

/// `kind or funcs_kind` of a `LIST_CHECK_RE` match: the `AC_CHECK_*` kind, else the `GL_CHECK_FUNCS_*` one.
fn list_kind<'t>(caps: &Captures<'t>) -> &'t str {
    let kind = group(caps, 1);
    if kind.is_empty() { group(caps, 2) } else { kind }
}

/// autoconf's spelling of a subject in a cache variable (translate.cache_var).
fn cache_name(subject: &str) -> String {
    NON_IDENT_RE
        .replace_all(&subject.trim().replace('*', "p"), "_")
        .to_lowercase()
}

/// The text of a call from just after its opening paren to its closing one.
fn call_span(text: &str, start: usize) -> &str {
    let bytes = text.as_bytes();
    let (mut depth, mut index) = (1i32, start);
    while index < bytes.len() && depth != 0 {
        depth += match bytes[index] {
            b'(' => 1,
            b')' => -1,
            _ => 0,
        };
        index += 1;
    }
    &text[start..index]
}

/// The header spelling of `GL_NEXT_HEADER(S)`: `sys/stat.h` -> `SYS_STAT_H`.
fn header_upper(header: &str) -> String {
    NON_ALNUM_RE.replace_all(header, "_").to_uppercase()
}

/// The substs the `GL_NEXT_HEADERS` / `GL_NEXT_HEADER` macros of a BUILD file provide.
fn macro_substs(text: &str) -> IndexSet<String> {
    let mut out = IndexSet::new();
    for caps in NEXT_HEADERS_RE.captures_iter(text) {
        for header in QUOTED_RE.captures_iter(group(&caps, 1)) {
            let upper = header_upper(group(&header, 1));
            out.insert(format!("NEXT_{upper}"));
            out.insert(format!("NEXT_AS_FIRST_DIRECTIVE_{upper}"));
        }
    }
    // `GL_NEXT_HEADER("stdarg.h")` / `GL_NEXT_HEADER(..., name = "NEXT_STDARG_H")`: one subst,
    // named by `name` or after the header.
    for found in NEXT_HEADER_RE.find_iter(text) {
        let span = call_span(text, found.end());
        let named = NAME_KWARG_RE.captures(span);
        let quoted = QUOTED_RE.captures(span);
        if let Some(named) = named {
            out.insert(group(&named, 1).to_string());
        } else if let Some(quoted) = quoted {
            out.insert(format!("NEXT_{}", header_upper(group(&quoted, 1))));
        }
    }
    out
}

/// The names the checks carrying `subst = True` both define and substitute (the span to the
/// call's closing paren), and the names probes substitute by `subst = "NAME"` (getrusage's
/// `define = "HAVE_GETRUSAGE", subst = "HAVE_GETRUSAGE"`): one producer either way.
fn subst_true_names(text: &str) -> IndexSet<String> {
    let mut out = IndexSet::new();
    for caps in CHECK_CALL_RE.captures_iter(text) {
        let span = call_span(text, match_end(&caps));
        let Some(subst) = SUBST_KWARG_RE.captures(span) else {
            continue;
        };
        if !group(&subst, 2).is_empty() {
            out.insert(group(&subst, 2).to_string());
            continue;
        }
        let kind = group(&caps, 1);
        let named = DEFINE_KWARG_RE.captures(span);
        let quoted = QUOTED_RE.captures(span);
        if let Some(named) = named {
            out.insert(group(&named, 1).to_string());
        } else if let Some(quoted) = quoted.as_ref().filter(|_| NAMED_CHECKS.contains(&kind)) {
            out.insert(group(quoted, 1).to_string());
        } else if let Some(quoted) = quoted.as_ref().filter(|_| kind.starts_with("AC_CHECK_")) {
            out.insert(have_name(group(quoted, 1), kind == "AC_CHECK_DECL"));
        }
    }
    out
}

/// autoconf's HAVE_* (HAVE_DECL_*) spelling of a checked subject.
fn have_name(subject: &str, decl: bool) -> String {
    let prefix = if decl { "HAVE_DECL_" } else { "HAVE_" };
    format!(
        "{prefix}{}",
        NON_IDENT_RE
            .replace_all(&subject.trim().replace('*', "P"), "_")
            .to_uppercase()
    )
}

/// Python's `str.splitlines()`: the line boundaries are more than `\n`.
fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        out.push(&text[start..index]);
        let mut next = index + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|&(_, n)| n == '\n') {
            chars.next();
            next += 1;
        }
        start = next;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// The defines the checks in `text` produce: the explicit ones and the HAVE_* / HAVE_DECL_* of
/// the list macros.
fn define_names(text: &str) -> IndexSet<String> {
    let mut out: IndexSet<String> = DEFINE_RE
        .captures_iter(text)
        .map(|c| group(&c, 1).to_string())
        .collect();
    for caps in LIST_CHECK_RE.captures_iter(text) {
        let kind = list_kind(&caps);
        for item in LIST_ITEM_RE.captures_iter(group(&caps, 3)) {
            out.insert(have_name(group(&item, 1), kind == "DECLS"));
        }
    }
    out
}

/// `text` without its `select(...)` calls: what is left holds on every platform.
fn without_selects(text: &str) -> String {
    let mut out = String::new();
    let mut at = 0;
    for found in SELECT_RE.find_iter(text) {
        if found.start() < at {
            continue; // a select() inside one already left out
        }
        out.push_str(&text[at..found.start()]);
        at = found.end() + call_span(text, found.end()).len();
    }
    out.push_str(&text[at..]);
    out
}

/// The package and the target a port label names (`//gnulib/m4/fstat` is `fstat` of that
/// package), None for a label without a package.
fn label_parts(label: &str) -> Option<(&str, &str)> {
    let (_, after) = label.split_once("//")?;
    Some(match after.split_once(':') {
        Some((package, target)) => (package, target),
        None => (after, after.rsplit('/').next().unwrap_or(after)),
    })
}

/// The port a BUILD file describes: its targets, the AC_SUBST names and the defines its checks
/// provide (list macros expanded to their HAVE_* names), the automake conditionals it spells as
/// `<NAME>_TRUE` substs, and the upstream m4 file from the docstring URL.
pub fn parse_build(package: &str, text: &str) -> Port {
    let mut port = Port::new(package);
    if let Some(caps) = BLOB_URL_RE.captures(text) {
        port.m4_file = Some(group(&caps, 1).to_string());
        port.url = Some(group(&caps, 0).to_string());
    }
    port.targets = NAME_RE.captures_iter(text).map(|c| group(&c, 1).to_string()).collect();
    port.dual = subst_true_names(text);
    port.substs = SUBST_RE.captures_iter(text).map(|c| group(&c, 1).to_string()).collect();
    port.substs.extend(macro_substs(text));
    port.substs.extend(port.dual.iter().cloned());
    port.defines = DEFINE_RE
        .captures_iter(text)
        .map(|c| group(&c, 1).to_string())
        .collect();
    port.conditionals = AM_CONDITIONAL_RE
        .captures_iter(text)
        .map(|c| (group(&c, 1).to_string(), group(&c, 2).to_string()))
        .collect();
    port.deps = PORT_DEP_RE
        .captures_iter(text)
        .map(|c| group(&c, 1).to_string())
        .filter(|d| d != package)
        .collect();
    port.variables = VARIABLE_RE
        .captures_iter(text)
        .map(|c| group(&c, 1).to_string())
        .collect();
    port.cache = CHECK_NAME_RE
        .captures_iter(text)
        .map(|c| group(&c, 1).to_string())
        .collect();
    port.cache.extend(implicit_cache(text));
    for block in RULE_BLOCK_RE.captures_iter(text) {
        let Some(name) = RULE_NAME_RE.captures(group(&block, 1)) else {
            continue;
        };
        let name = group(&name, 1).to_string();
        let always = without_selects(group(&block, 1));
        let defines = define_names(&always);
        if !defines.is_empty() {
            port.target_defines.insert(name.clone(), defines);
        }
        let deps: IndexSet<String> = PORT_LABEL_RE
            .find_iter(&always)
            .filter_map(|m| label_parts(m.as_str().trim_matches('"')))
            .map(|(dep_package, target)| format!("{dep_package}:{target}"))
            .chain(
                LOCAL_LABEL_RE
                    .captures_iter(&always)
                    .map(|c| format!("{package}:{}", group(&c, 1))),
            )
            .collect();
        if !deps.is_empty() {
            port.target_deps.insert(name, deps);
        }
    }
    for block in DEFAULTS_BLOCK_RE.captures_iter(text) {
        let mut current: Option<&str> = None;
        for line in splitlines(group(&block, 1)) {
            if let Some(attr) = DEFAULTS_ATTR_RE.captures(line) {
                current = Some(group(&attr, 1));
            } else if ATTR_LINE_RE.is_match(line) {
                current = None;
            } else if let Some(bucket) = current
                && let Some(key) = DICT_KEY_RE.captures(line)
            {
                let name = group(&key, 1).to_string();
                match bucket {
                    "substs" => port.default_substs.insert(name),
                    "variables" => port.default_variables.insert(name),
                    _ => port.default_defines.insert(name),
                };
            }
        }
    }
    for caps in LIST_CHECK_RE.captures_iter(text) {
        let kind = list_kind(&caps);
        for item in LIST_ITEM_RE.captures_iter(group(&caps, 3)) {
            let item = group(&item, 1);
            port.defines.insert(have_name(item, kind == "DECLS"));
            let prefix = cache_prefix(kind.trim_end_matches('S'));
            port.probes.insert(
                have_name(item, kind == "DECLS"),
                format!("{prefix}{}", cache_name(item)),
            );
        }
    }
    for caps in SINGULAR_CHECK_RE.captures_iter(text) {
        let (kind, subject) = (group(&caps, 1), group(&caps, 2));
        let span = call_span(text, match_end(&caps));
        let define = match DEFINE_KWARG_RE.captures(span) {
            Some(named) => group(&named, 1).to_string(),
            None => have_name(subject, kind == "DECL"),
        };
        // The probe's cache variable: the `name =` it gives itself (getdelim's
        // `_gl_cv_func_getdelim`), else autoconf's spelling.
        let cache = match NAME_KWARG_RE.captures(span) {
            Some(cache) => group(&cache, 1).to_string(),
            None => format!("{}{}", cache_prefix(kind), cache_name(subject)),
        };
        port.probes.insert(define, cache);
    }
    port
}

/// One `[[ports]]` entry of `index.toml`, as `from_snapshot` reads it.
#[derive(Deserialize)]
struct SnapshotEntry {
    /// `package`, required.
    package: String,
    /// `targets`, required.
    targets: Vec<String>,
    /// `substs`, empty when absent.
    #[serde(default)]
    substs: Vec<String>,
    /// `defines`, empty when absent.
    #[serde(default)]
    defines: Vec<String>,
    /// `conditionals`, empty when absent.
    #[serde(default)]
    conditionals: OrderedTable<String>,
    /// `deps`, empty when absent.
    #[serde(default)]
    deps: Vec<String>,
    /// `variables`, empty when absent.
    #[serde(default)]
    variables: Vec<String>,
    /// `cache`, empty when absent.
    #[serde(default)]
    cache: Vec<String>,
    /// `dual`, empty when absent.
    #[serde(default)]
    dual: Vec<String>,
    /// `default_substs`, empty when absent.
    #[serde(default)]
    default_substs: Vec<String>,
    /// `default_variables`, empty when absent.
    #[serde(default)]
    default_variables: Vec<String>,
    /// `default_defines`, empty when absent.
    #[serde(default)]
    default_defines: Vec<String>,
    /// `probes`, empty when absent.
    #[serde(default)]
    probes: OrderedTable<String>,
    /// `target_defines`, empty when absent.
    #[serde(default)]
    target_defines: OrderedTable<Vec<String>>,
    /// `target_deps`, empty when absent.
    #[serde(default)]
    target_deps: OrderedTable<Vec<String>>,
    /// `m4_file`, None when absent.
    #[serde(default)]
    m4_file: Option<String>,
    /// `url`, None when absent.
    #[serde(default)]
    url: Option<String>,
}

/// The whole of `index.toml`: its `[[ports]]` array (required, as `data["ports"]` is).
#[derive(Deserialize)]
struct Snapshot {
    /// The port entries in file order.
    ports: Vec<SnapshotEntry>,
}

/// A TOML table of strings or string lists read in file order (`tomllib` gives an
/// insertion-ordered dict; `indexmap`'s own serde support is not enabled in this crate).
struct OrderedTable<V>(IndexMap<String, V>);

impl<V> Default for OrderedTable<V> {
    fn default() -> OrderedTable<V> {
        OrderedTable(IndexMap::new())
    }
}

impl<'de, V: Deserialize<'de>> Deserialize<'de> for OrderedTable<V> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<OrderedTable<V>, D::Error> {
        struct TableVisitor<V>(PhantomData<V>);

        impl<'de, V: Deserialize<'de>> Visitor<'de> for TableVisitor<V> {
            type Value = OrderedTable<V>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a table of strings or of string lists")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OrderedTable<V>, A::Error> {
                let mut out = IndexMap::new();
                while let Some((key, value)) = map.next_entry::<String, V>()? {
                    out.insert(key, value);
                }
                Ok(OrderedTable(out))
            }
        }

        deserializer.deserialize_map(TableVisitor(PhantomData))
    }
}

/// Macro name / m4 file -> port target lookup.
///
/// The maps hold indices into `ports` (the Python holds the `Port` objects themselves).
#[derive(Debug, Clone, PartialEq)]
pub struct PortIndex {
    /// Every port, sorted by package.
    pub ports: Vec<Port>,
    /// Package path -> index into `ports`.
    pub by_package: IndexMap<String, usize>,
    /// Upstream m4 file -> the first port (by package) that ports it.
    pub by_file: IndexMap<String, usize>,
    /// Target name -> the ports (by package) with a target of that name.
    pub by_name: IndexMap<String, Vec<usize>>,
}

impl PortIndex {
    /// An index over `port_list`, sorted by package.
    pub fn new(mut port_list: Vec<Port>) -> PortIndex {
        port_list.sort_by(|a, b| a.package.cmp(&b.package));
        let mut by_package = IndexMap::new();
        let mut by_file: IndexMap<String, usize> = IndexMap::new();
        let mut by_name: IndexMap<String, Vec<usize>> = IndexMap::new();
        for (index, port) in port_list.iter().enumerate() {
            by_package.insert(port.package.clone(), index);
        }
        for (index, port) in port_list.iter().enumerate() {
            if let Some(m4_file) = port.m4_file.as_ref().filter(|f| !f.is_empty()) {
                by_file.entry(m4_file.clone()).or_insert(index);
            }
            for target in &port.targets {
                by_name.entry(target.clone()).or_default().push(index);
            }
        }
        PortIndex {
            ports: port_list,
            by_package,
            by_file,
            by_name,
        }
    }

    // -- construction -----------------------------------------------------

    /// `package -> BUILD.bazel path` (missing files are skipped).
    pub fn from_files(build_files: &BTreeMap<String, PathBuf>) -> Result<PortIndex, Error> {
        let mut port_list = Vec::new();
        for (package, path) in build_files {
            if !path.is_file() {
                continue;
            }
            let text = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
            port_list.push(parse_build(package, &text));
        }
        Ok(PortIndex::new(port_list))
    }

    /// Scan a checkout; packages are discovered on disk.
    pub fn from_workspace(root: &Path) -> Result<PortIndex, Error> {
        let mut files = BTreeMap::new();
        for base in ["gnulib/m4", "autoconf/macros", "gnulib/macros"] {
            let directory = root.join(base);
            if !directory.is_dir() {
                continue;
            }
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&directory)?
                .map(|e| e.map(|e| e.path()))
                .collect::<Result<_, _>>()?;
            entries.sort();
            for entry in entries {
                let build = entry.join("BUILD.bazel");
                if entry.is_dir() && build.is_file() {
                    let name = entry
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    files.insert(format!("{base}/{name}"), build);
                }
            }
        }
        PortIndex::from_files(&files)
    }

    /// Load `index.toml` (from runfiles when no path is given).
    pub fn from_snapshot(path: Option<&Path>) -> Result<PortIndex, Error> {
        let path = match path {
            Some(path) => path.to_path_buf(),
            None => snapshot_path()?,
        };
        let data: Snapshot = toml::from_str(&std::fs::read_to_string(&path)?)?;
        Ok(PortIndex::new(
            data.ports
                .into_iter()
                .map(|entry| Port {
                    package: entry.package,
                    targets: entry.targets.into_iter().collect(),
                    substs: entry.substs.into_iter().collect(),
                    defines: entry.defines.into_iter().collect(),
                    conditionals: entry.conditionals.0,
                    deps: entry.deps.into_iter().collect(),
                    variables: entry.variables.into_iter().collect(),
                    cache: entry.cache.into_iter().collect(),
                    dual: entry.dual.into_iter().collect(),
                    default_substs: entry.default_substs.into_iter().collect(),
                    default_variables: entry.default_variables.into_iter().collect(),
                    default_defines: entry.default_defines.into_iter().collect(),
                    probes: entry.probes.0,
                    target_defines: lists(entry.target_defines),
                    target_deps: lists(entry.target_deps),
                    m4_file: entry.m4_file,
                    url: entry.url,
                })
                .collect(),
        ))
    }

    /// The index as the text of index.toml: a header saying how it is generated, one
    /// `[[ports]]` table per package, stable key order, empty fields omitted.
    pub fn to_snapshot(&self) -> String {
        let rows: Vec<Vec<(&str, TomlCell<'_>)>> = self
            .ports
            .iter()
            .map(|port| {
                vec![
                    ("package", TomlCell::Str(Some(&port.package))),
                    ("m4_file", TomlCell::Str(port.m4_file.as_deref())),
                    ("url", TomlCell::Str(port.url.as_deref())),
                    ("targets", TomlCell::List(sorted(&port.targets))),
                    ("substs", TomlCell::List(sorted(&port.substs))),
                    ("defines", TomlCell::List(sorted(&port.defines))),
                    ("conditionals", TomlCell::Table(sorted_items(&port.conditionals))),
                    ("deps", TomlCell::List(sorted(&port.deps))),
                    ("variables", TomlCell::List(sorted(&port.variables))),
                    ("cache", TomlCell::List(sorted(&port.cache))),
                    ("dual", TomlCell::List(sorted(&port.dual))),
                    ("default_substs", TomlCell::List(sorted(&port.default_substs))),
                    ("default_variables", TomlCell::List(sorted(&port.default_variables))),
                    ("default_defines", TomlCell::List(sorted(&port.default_defines))),
                    ("probes", TomlCell::Table(sorted_items(&port.probes))),
                    ("target_defines", TomlCell::Lists(sorted_lists(&port.target_defines))),
                    ("target_deps", TomlCell::Lists(sorted_lists(&port.target_deps))),
                ]
            })
            .collect();
        format!(
            "{}\n{}",
            toml_header(
                UPDATE_COMMAND,
                "the hand ports of this repository (//gnulib/m4, //autoconf/macros, //gnulib/macros): their targets \
                 and the results they provide",
            ),
            toml_table_array("ports", &rows)
        )
    }

    /// Every substitution some port provides, as a result or as a default.
    pub fn substs(&self) -> IndexSet<String> {
        let mut out = IndexSet::new();
        for port in &self.ports {
            out.extend(port.substs.iter().cloned());
            out.extend(port.default_substs.iter().cloned());
        }
        out
    }

    /// The substitutions some port's checks produce (a probe's `subst =` included, the defaults
    /// not): a name here has a result of its own on every platform (an arm substitutes a constant
    /// where the probe does not run), which a condition may name bare.
    pub fn result_substs(&self) -> IndexSet<String> {
        self.ports.iter().flat_map(|port| port.substs.iter().cloned()).collect()
    }

    /// The substitutions some port's own `checks.AC_SUBST` produces (not a probe's `subst =`,
    /// not a default): a condition over one of these names means that result.
    pub fn plain_substs(&self) -> IndexSet<String> {
        self.ports
            .iter()
            .flat_map(|port| port.substs.iter().filter(|s| !port.dual.contains(*s)).cloned())
            .collect()
    }

    /// HAVE_* name -> the cache variable of the one probe producing it across the ports; a name two
    /// ports probe differently is left out.
    pub fn probes(&self) -> IndexMap<String, String> {
        let mut out: IndexMap<String, String> = IndexMap::new();
        let mut conflicting: IndexSet<String> = IndexSet::new();
        for port in &self.ports {
            for (name, cache) in &port.probes {
                if out.entry(name.clone()).or_insert_with(|| cache.clone()) != cache {
                    conflicting.insert(name.clone());
                }
            }
        }
        out.into_iter()
            .filter(|(name, _)| !conflicting.contains(name))
            .collect()
    }

    /// Every M4 variable some port provides as a result (`checks.M4_VARIABLE`): a shell
    /// variable holding the words GNU assigns (`gl_cv_have_unlimited_file_name_length` is "no"
    /// when PATH_MAX is defined), compared by value, where a probe compares by success.
    pub fn variables(&self) -> IndexSet<String> {
        self.ports
            .iter()
            .flat_map(|port| port.variables.iter().cloned())
            .collect()
    }

    /// Every define, substitution and M4 variable some port provides, as a result or as a default.
    pub fn provided(&self) -> IndexSet<String> {
        let mut out = IndexSet::new();
        for port in &self.ports {
            out.extend(port.defines.iter().cloned());
            out.extend(port.substs.iter().cloned());
            out.extend(port.variables.iter().cloned());
            out.extend(port.default_substs.iter().cloned());
            out.extend(port.default_variables.iter().cloned());
            out.extend(port.default_defines.iter().cloned());
        }
        out
    }

    /// The ports that provide `name` as a define, subst, M4 variable, cache variable or default.
    pub fn providers_of(&self, name: &str) -> Vec<&Port> {
        self.ports
            .iter()
            .filter(|port| {
                port.defines.contains(name)
                    || port.substs.contains(name)
                    || port.variables.contains(name)
                    || port.cache.contains(name)
                    || port.default_substs.contains(name)
                    || port.default_variables.contains(name)
                    || port.default_defines.contains(name)
            })
            .collect()
    }

    /// Every automake conditional some port spells, with its condition.
    pub fn conditionals(&self) -> IndexMap<String, String> {
        let mut out = IndexMap::new();
        for port in &self.ports {
            out.extend(port.conditionals.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        out
    }

    /// Names that are a subst of one port and a define of a port (the same or another), from
    /// different checks: conditions must say which result they mean.  A name one check both
    /// defines and substitutes (`dual`) is one producer and stays unambiguous.
    pub fn ambiguous(&self) -> IndexSet<String> {
        let dual: IndexSet<&String> = self.ports.iter().flat_map(|port| port.dual.iter()).collect();
        let defines: IndexSet<&String> = self.ports.iter().flat_map(|port| port.defines.iter()).collect();
        self.substs()
            .into_iter()
            .filter(|name| defines.contains(name) && !dual.contains(name))
            .collect()
    }

    /// The defines the port targets `labels` name always produce, through the targets they
    /// depend on too, each with the label of the target producing it.  Only what holds on
    /// every platform is followed (nothing under a `select()`): each name has a result
    /// wherever the labels are dependencies.
    pub fn reachable_defines(&self, labels: &[String]) -> IndexMap<String, String> {
        let mut queue: VecDeque<String> = labels
            .iter()
            .filter_map(|label| label_parts(label))
            .map(|(package, target)| format!("{package}:{target}"))
            .collect();
        let mut seen: IndexSet<String> = IndexSet::new();
        let mut out: IndexMap<String, String> = IndexMap::new();
        while let Some(key) = queue.pop_front() {
            let Some((package, target)) = key.split_once(':') else {
                continue;
            };
            let Some(&at) = self.by_package.get(package) else {
                continue;
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            let port = &self.ports[at];
            if let Some(defines) = port.target_defines.get(target) {
                for name in defines {
                    out.entry(name.clone()).or_insert_with(|| port.label(Some(target)));
                }
            }
            if let Some(deps) = port.target_deps.get(target) {
                queue.extend(deps.iter().cloned());
            }
        }
        out.sort_unstable_keys();
        out
    }

    /// Human-readable differences between two indexes (empty when equal).
    pub fn differences(&self, other: &PortIndex) -> Vec<String> {
        let mut out = Vec::new();
        let mine: IndexSet<&String> = self.by_package.keys().collect();
        let theirs: IndexSet<&String> = other.by_package.keys().collect();
        let mut only_here: Vec<&&String> = mine.difference(&theirs).collect();
        only_here.sort();
        out.extend(only_here.into_iter().map(|p| format!("package only here: {p}")));
        let mut only_there: Vec<&&String> = theirs.difference(&mine).collect();
        only_there.sort();
        out.extend(only_there.into_iter().map(|p| format!("package only there: {p}")));
        let mut both: Vec<&&String> = mine.intersection(&theirs).collect();
        both.sort();
        for package in both {
            let (a, b) = (
                &self.ports[self.by_package[*package]],
                &other.ports[other.by_package[*package]],
            );
            if a.targets != b.targets || a.m4_file != b.m4_file {
                out.push(format!("package differs: {package}"));
            }
        }
        out
    }

    // -- lookup -----------------------------------------------------------

    /// The target providing macro `name`, defined in `loc_file` if known.  `library` says
    /// `loc_file` is one gnulib-tool wrote (gnulib-comp.m4's gl_FILE_LIST): a target of that
    /// name in one port is the macro, whatever the snapshot named the file (bison's
    /// m4/printf-posix-rpl.m4, since merged into printf-posix.m4).
    pub fn resolve(&self, name: &str, loc_file: Option<&str>, library: bool) -> Option<Resolution> {
        if let Some(loc_file) = loc_file.filter(|f| !f.is_empty())
            && let Some(port) = self.file_port(loc_file)
        {
            if port.targets.contains(name) && !name.ends_with("_DEFAULTS") {
                return Some(Resolution {
                    label: port.label(Some(name)),
                    package: port.package.clone(),
                    target: Some(name.to_string()),
                    reason: Reason::Target,
                });
            }
            if name.ends_with("_DEFAULTS") {
                return Some(port.defaults_resolution());
            }
            if port.aggregator().is_some_and(|a| !a.is_empty()) {
                return Some(Resolution {
                    label: port.label(None),
                    package: port.package.clone(),
                    target: None,
                    reason: Reason::File,
                });
            }
        }
        // `//autoconf/macros/AC_FOO` and `//gnulib/macros/FOO` are named after
        // the macro they port.
        for base in ["autoconf/macros", "gnulib/macros"] {
            if let Some(&index) = self.by_package.get(&format!("{base}/{name}")) {
                let port = &self.ports[index];
                let target = if port.targets.contains(name) { Some(name) } else { None };
                return Some(Resolution {
                    label: port.label(target),
                    package: port.package.clone(),
                    target: target.map(str::to_string),
                    reason: Reason::MacroPackage,
                });
            }
        }
        let candidates = self.by_name.get(name).map_or(&[][..], Vec::as_slice);
        if let [index] = candidates {
            let port = &self.ports[*index];
            return Some(Resolution {
                label: port.label(Some(name)),
                package: port.package.clone(),
                target: Some(name.to_string()),
                reason: if library { Reason::Target } else { Reason::Name },
            });
        }
        None
    }

    /// The port of the m4 file `loc_file` names (by its base name), if any.
    pub fn file_port(&self, loc_file: &str) -> Option<&Port> {
        self.by_file.get(&path_name(loc_file)).map(|&index| &self.ports[index])
    }
}

/// Python's `Path(path).name`: the last component, `""` for a root or a bare `.`.
fn path_name(path: &str) -> String {
    match Path::new(path).components().next_back() {
        Some(Component::Normal(name)) => name.to_string_lossy().into_owned(),
        Some(Component::ParentDir) => "..".to_string(),
        _ => String::new(),
    }
}

/// A set's members in sorted order (`sorted(port.targets)`).
fn sorted(items: &IndexSet<String>) -> Vec<&str> {
    let mut out: Vec<&str> = items.iter().map(String::as_str).collect();
    out.sort_unstable();
    out
}

/// A map's items in key order (`dict(sorted(port.probes.items()))`).
fn sorted_items(items: &IndexMap<String, String>) -> Vec<(&str, &str)> {
    let mut out: Vec<(&str, &str)> = items.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    out.sort_unstable();
    out
}

/// A map of sets in key order, each set sorted.
fn sorted_lists(items: &IndexMap<String, IndexSet<String>>) -> Vec<(&str, Vec<&str>)> {
    let mut out: Vec<(&str, Vec<&str>)> = items.iter().map(|(k, v)| (k.as_str(), sorted(v))).collect();
    out.sort_unstable();
    out
}

/// A table of lists as the map of sets a `Port` holds.
fn lists(table: OrderedTable<Vec<String>>) -> IndexMap<String, IndexSet<String>> {
    table
        .0
        .into_iter()
        .map(|(name, items)| (name, items.into_iter().collect()))
        .collect()
}

// NOTE(port): the Python writes the snapshot through `tools.convert.tomlout`; until that module
// is ported, the few forms `to_snapshot` needs (`header`, `table_array`, `key`, `value` over
// strings, lists and string tables) are mirrored privately here.

/// A row value of the snapshot: a string (None for an absent one), a list or a string table.
enum TomlCell<'a> {
    /// A string value, or None (left out of the table).
    Str(Option<&'a str>),
    /// A list of strings (left out when empty).
    List(Vec<&'a str>),
    /// An inline table of strings (left out when empty).
    Table(Vec<(&'a str, &'a str)>),
    /// An inline table of string lists (left out when empty).
    Lists(Vec<(&'a str, Vec<&'a str>)>),
}

impl TomlCell<'_> {
    /// `tomlout._is_empty`: None, an empty string, list or dict.
    fn is_empty(&self) -> bool {
        match self {
            TomlCell::Str(s) => s.is_none_or(str::is_empty),
            TomlCell::List(items) => items.is_empty(),
            TomlCell::Table(items) => items.is_empty(),
            TomlCell::Lists(items) => items.is_empty(),
        }
    }

    /// `tomlout.value`: the TOML text of the value.
    fn value(&self) -> String {
        match self {
            TomlCell::Str(Some(s)) => json_dumps(s),
            // NOTE(port): `json.dumps(None)` is `null`, which `table_array` never reaches.
            TomlCell::Str(None) => "null".to_string(),
            TomlCell::List(items) if items.is_empty() => "[]".to_string(),
            TomlCell::List(items) => {
                let body: String = items.iter().map(|v| format!("    {},\n", json_dumps(v))).collect();
                format!("[\n{body}]")
            }
            TomlCell::Table(items) => {
                let body: Vec<String> = items
                    .iter()
                    .map(|(k, v)| format!("{} = {}", toml_key(k), json_dumps(v)))
                    .collect();
                format!("{{ {} }}", body.join(", "))
            }
            TomlCell::Lists(items) => {
                let body: Vec<String> = items
                    .iter()
                    .map(|(k, v)| {
                        let list: Vec<String> = v.iter().map(|item| json_dumps(item)).collect();
                        format!("{} = [{}]", toml_key(k), list.join(", "))
                    })
                    .collect();
                format!("{{ {} }}", body.join(", "))
            }
        }
    }
}

static BARE_KEY_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_-]+\n?$"));

/// `tomlout.key`: a TOML key, bare when it may be, quoted otherwise.
fn toml_key(name: &str) -> String {
    // NOTE(port): Python's `$` also matches before a trailing newline, hence the `\n?`.
    if BARE_KEY_RE.is_match(name) {
        name.to_string()
    } else {
        json_dumps(name)
    }
}

/// `tomlout.header`: the comment that opens a generated file.
fn toml_header(command: &str, what: &str) -> String {
    format!("# @generated: {what}.\n# Regenerate with `{command}`; do not edit.\n")
}

/// `tomlout.table_array`: `[[name]]` entries, one per row, keys in the row's order, empty values
/// left out.
fn toml_table_array(name: &str, rows: &[Vec<(&str, TomlCell<'_>)>]) -> String {
    let mut out = Vec::new();
    for row in rows {
        let mut lines = vec![format!("[[{}]]", toml_key(name))];
        for (k, v) in row {
            if v.is_empty() {
                continue;
            }
            lines.push(format!("{} = {}", toml_key(k), v.value()));
        }
        out.push(lines.join("\n"));
    }
    format!("{}\n", out.join("\n\n"))
}

/// Python's `json.dumps(str)` with its default `ensure_ascii`: `"`, `\` and everything outside
/// printable ASCII escaped, non-ASCII as `\uXXXX` (surrogate pairs beyond the BMP).
fn json_dumps(text: &str) -> String {
    let mut out = String::from("\"");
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
            _ => {
                let n = c as u32;
                if n < 0x10000 {
                    let _ = write!(out, "\\u{n:04x}");
                } else {
                    let n = n - 0x10000;
                    let (high, low) = (0xd800 | ((n >> 10) & 0x3ff), 0xdc00 | (n & 0x3ff));
                    let _ = write!(out, "\\u{high:04x}\\u{low:04x}");
                }
            }
        }
    }
    out.push('"');
    out
}

// NOTE(port): a private stand-in for `python.runfiles.Runfiles` (`RUNFILES_MANIFEST_FILE`,
// `RUNFILES_DIR`, `<argv0>.runfiles`); a shared resolver replaces it later.  The repo mapping
// is not consulted: `_main` is already a canonical name.

/// `Runfiles.Create().Rlocation(path)`: the runfile `path` names, if a runfiles tree is found.
fn rlocation(path: &str) -> Option<PathBuf> {
    autotools::rlocation(path)
}

/// `index.toml` through the runfiles (the converter only ever runs under Bazel).
pub fn snapshot_path() -> Result<PathBuf, Error> {
    match rlocation(SNAPSHOT_RLOCATION) {
        Some(found) if found.exists() => Ok(found),
        _ => Err(Error::SnapshotNotFound),
    }
}

/// The rules_cc_autoconf checkout a generator writes into: `explicit` (a `--workspace` flag),
/// else the one `bazel run` was started from (`BUILD_WORKSPACE_DIRECTORY`), else the working
/// directory.
pub fn workspace_root(explicit: Option<&Path>) -> PathBuf {
    if let Some(explicit) = explicit {
        return explicit.to_path_buf();
    }
    if let Some(root) = std::env::var_os("BUILD_WORKSPACE_DIRECTORY") {
        return PathBuf::from(root);
    }
    // NOTE(port): the Python falls back to the tree its module sits in; the binary has no
    // source tree, and `bazel run` always sets BUILD_WORKSPACE_DIRECTORY.
    PathBuf::from(".")
}

/// The checkout `bazel run` was started from, when it holds the hand ports (`gnulib/m4`);
/// None otherwise (an exported binary, or a run from another workspace).
pub fn ports_checkout() -> Option<PathBuf> {
    let root = std::env::var_os("BUILD_WORKSPACE_DIRECTORY").filter(|r| !r.is_empty())?;
    let root = PathBuf::from(root);
    if root.join("gnulib/m4").is_dir() {
        Some(root)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FSTAT: &str = r#""""https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/fstat.m4"""

autoconf(
    name = "gl_FUNC_FSTAT",
)

autoconf(
    name = "fstat",
)
"#;

    const SYS_STAT_H: &str = r#""""https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/sys_stat_h.m4"""
autoconf(name = "gl_SYS_STAT_H")
autoconf(name = "gl_SYS_STAT_H_DEFAULTS")
autoconf(name = "sys_stat_h")
"#;

    const EXTENSIONS: &str = r#""""https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/extensions.m4"""
autoconf(name = "extensions")
"#;

    const CANONICAL_HOST: &str = r#""""AC_CANONICAL_HOST"""
autoconf(name = "AC_CANONICAL_HOST")
"#;

    const STRERROR_R: &str = r#""""docs"""
autoconf(name = "ac_cv_func_strerror_r")
autoconf(name = "HAVE_STRERROR_R")
autoconf(name = "AC_FUNC_STRERROR_R")
"#;

    fn make_index() -> PortIndex {
        PortIndex::new(vec![
            parse_build("gnulib/m4/fstat", FSTAT),
            parse_build("gnulib/m4/sys_stat_h", SYS_STAT_H),
            parse_build("gnulib/m4/extensions", EXTENSIONS),
            parse_build("autoconf/macros/AC_CANONICAL_HOST", CANONICAL_HOST),
            parse_build("autoconf/macros/AC_FUNC_STRERROR_R", STRERROR_R),
        ])
    }

    /// `helpers.must`: the value a lookup is expected to have found.
    fn must<T>(value: Option<T>) -> T {
        value.expect("the lookup finds a value")
    }

    fn set(items: &[&str]) -> IndexSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn map(items: &[(&str, &str)]) -> IndexMap<String, String> {
        items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    // ---- Parsing BUILD files and resolving macros

    #[test]
    fn test_parse_build() {
        let port = parse_build("gnulib/m4/fstat", FSTAT);
        assert_eq!(port.m4_file.as_deref(), Some("fstat.m4"));
        assert_eq!(port.targets, set(&["gl_FUNC_FSTAT", "fstat"]));
        assert_eq!(port.aggregator(), Some("fstat"));
        assert_eq!(port.label(Some("fstat")), "//gnulib/m4/fstat");
        assert_eq!(port.label(Some("gl_FUNC_FSTAT")), "//gnulib/m4/fstat:gl_FUNC_FSTAT");
        assert!(must(port.url.as_deref()).ends_with("/m4/fstat.m4"));
    }

    const STAT_TIME: &str = r#""""https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/stat-time.m4"""

autoconf(
    name = "gl_STAT_TIME",
    checks = [
        checks.AC_DEFINE("HAVE_ALWAYS", "1"),
    ] + select({
        "@platforms//os:linux": [
            checks.AC_DEFINE("HAVE_ON_LINUX", "1"),
        ],
        "//conditions:default": [],
    }),
    deps = [
        "//gnulib/m4/sys_time_h:HAVE_SYS_TIME_H",
    ] + select({
        "@platforms//os:windows": ["//gnulib/m4/sys_time_h:gl_SYS_TIME_H"],
        "//conditions:default": [],
    }),
)

autoconf(
    name = "stat-time",
    deps = [
        ":gl_STAT_TIME",
    ],
)
"#;

    const SYS_TIME_H: &str = r#""""https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/sys_time_h.m4"""

autoconf(
    name = "HAVE_SYS_TIME_H",
    checks = [
        checks.AC_CHECK_HEADER(
            "sys/time.h",
            define = "HAVE_SYS_TIME_H",
        ),
    ],
)

autoconf(
    name = "gl_SYS_TIME_H",
    checks = [
        macros.AC_CHECK_HEADERS(["winsock2.h"]),
    ],
    deps = [
        ":HAVE_SYS_TIME_H",
    ],
)

autoconf(
    name = "sys_time_h",
    deps = [
        ":gl_SYS_TIME_H",
    ],
)
"#;

    #[test]
    fn test_variant_names_the_shape_for_the_defined_macros() {
        // `T+X` is T for a project that defines X; `T+X+Y` needs both and wins over `T+X`.
        // Another target's variants and a target that merely starts with the name are not T's.
        let port = parse_build(
            "gnulib/m4/fseeko",
            r#"
autoconf(
    name = "gl_FUNC_FSEEKO",
)

autoconf(
    name = "gl_FUNC_FSEEKO+gl_FUNC_FFLUSH_STDIN",
)

autoconf(
    name = "gl_FUNC_FSEEKO+gl_FUNC_FFLUSH_STDIN+gl_OTHER",
)

autoconf(
    name = "gl_FUNC_FSEEKO_have",
)

autoconf(
    name = "fseeko",
)

autoconf(
    name = "fseeko+gl_FUNC_FFLUSH_STDIN",
)
"#,
        );
        let none = |_: &str| false;
        let fflush = |name: &str| name == "gl_FUNC_FFLUSH_STDIN";
        let both = |name: &str| name == "gl_FUNC_FFLUSH_STDIN" || name == "gl_OTHER";
        assert_eq!(port.variant("gl_FUNC_FSEEKO", none), None);
        assert_eq!(
            port.variant("gl_FUNC_FSEEKO", fflush),
            Some("gl_FUNC_FSEEKO+gl_FUNC_FFLUSH_STDIN")
        );
        assert_eq!(
            port.variant("gl_FUNC_FSEEKO", both),
            Some("gl_FUNC_FSEEKO+gl_FUNC_FFLUSH_STDIN+gl_OTHER")
        );
        assert_eq!(port.variant("fseeko", fflush), Some("fseeko+gl_FUNC_FFLUSH_STDIN"));
        assert_eq!(port.variant("gl_FUNC", both), None);
        assert_eq!(
            port.label(port.variant("fseeko", fflush)),
            "//gnulib/m4/fseeko:fseeko+gl_FUNC_FFLUSH_STDIN"
        );
    }

    #[test]
    fn test_reachable_defines_follow_targets() {
        // A dependency reaches the defines of the targets it names, through their deps, and
        // nothing a select() decides: stat-time brings HAVE_SYS_TIME_H but none of what the
        // rest of sys_time_h produces.
        let index = PortIndex::new(vec![
            parse_build("gnulib/m4/stat-time", STAT_TIME),
            parse_build("gnulib/m4/sys_time_h", SYS_TIME_H),
        ]);
        assert_eq!(
            index.reachable_defines(&["@rules_cc_autoconf//gnulib/m4/stat-time".to_string()]),
            map(&[
                ("HAVE_ALWAYS", "//gnulib/m4/stat-time:gl_STAT_TIME"),
                ("HAVE_SYS_TIME_H", "//gnulib/m4/sys_time_h:HAVE_SYS_TIME_H"),
            ])
        );
        assert_eq!(
            index.reachable_defines(&["//gnulib/m4/sys_time_h".to_string(), "//not/a/port".to_string()]),
            map(&[
                ("HAVE_SYS_TIME_H", "//gnulib/m4/sys_time_h:HAVE_SYS_TIME_H"),
                ("HAVE_WINSOCK2_H", "//gnulib/m4/sys_time_h:gl_SYS_TIME_H"),
            ])
        );
    }

    #[test]
    fn test_target_results_survive_the_snapshot() {
        let index = PortIndex::new(vec![
            parse_build("gnulib/m4/stat-time", STAT_TIME),
            parse_build("gnulib/m4/sys_time_h", SYS_TIME_H),
        ]);
        let tmp = tempfile::tempdir().expect("a temporary directory");
        let path = tmp.path().join("index.toml");
        std::fs::write(&path, index.to_snapshot()).expect("the snapshot is written");
        let read = PortIndex::from_snapshot(Some(&path)).expect("the snapshot reads back");
        assert_eq!(read.ports, index.ports);
    }

    #[test]
    fn test_resolve_by_definition_file() {
        let index = make_index();
        let exact = must(index.resolve("gl_FUNC_FSTAT", Some("m4/fstat.m4"), false));
        assert_eq!(
            (exact.label.as_str(), exact.reason, exact.exact()),
            ("//gnulib/m4/fstat:gl_FUNC_FSTAT", Reason::Target, true)
        );
        // Windows spelling of the location.
        assert_eq!(
            must(index.resolve("gl_FUNC_FSTAT", Some("m4\\fstat.m4"), false)).label,
            "//gnulib/m4/fstat:gl_FUNC_FSTAT"
        );
        // A macro of a ported file without its own target: the package.
        let aggregate = must(index.resolve("gl_PREREQ_FSTAT", Some("m4/fstat.m4"), false));
        assert_eq!(
            (aggregate.label.as_str(), aggregate.reason, aggregate.exact()),
            ("//gnulib/m4/fstat", Reason::File, false)
        );
        // Macros whose name differs from the file: the file wins.
        assert_eq!(
            must(index.resolve("gl_USE_SYSTEM_EXTENSIONS", Some("m4/extensions.m4"), false)).label,
            "//gnulib/m4/extensions"
        );
    }

    #[test]
    fn test_resolve_by_name() {
        let index = make_index();
        assert_eq!(
            must(index.resolve("AC_CANONICAL_HOST", None, false)).label,
            "//autoconf/macros/AC_CANONICAL_HOST"
        );
        assert_eq!(
            must(index.resolve("AC_CANONICAL_HOST", None, false)).reason,
            Reason::MacroPackage
        );
        assert_eq!(
            must(index.resolve("HAVE_STRERROR_R", None, false)).label,
            "//autoconf/macros/AC_FUNC_STRERROR_R:HAVE_STRERROR_R"
        );
        assert_eq!(
            must(index.resolve("gl_SYS_STAT_H", None, false)).label,
            "//gnulib/m4/sys_stat_h:gl_SYS_STAT_H"
        );
        assert!(index.resolve("gl_UNKNOWN", None, false).is_none());
        assert!(index.resolve("gl_UNKNOWN", Some("m4/unknown.m4"), false).is_none());
    }

    // ---- Results a port produces through macros

    /// What a port provides through macros and `subst = True` counts: errno_h's GL_NEXT_HEADERS
    /// gives NEXT_ERRNO_H, uchar_h's AC_COMPUTE_INT(..., subst = True) gives BITSIZEOF_WCHAR_T; the
    /// converter must not supply either itself.
    #[test]
    fn test_next_headers_and_subst_true_are_substs() {
        let text = r##"autoconf(
    name = "x",
    checks = gl_macros.GL_NEXT_HEADERS(
        ["errno.h", "sys/stat.h"],
        condition = "!gl_cv_header_errno_h_complete",
    ) + [
        checks.AC_COMPUTE_INT(
            "BITSIZEOF_WCHAR_T",
            "(int)(sizeof(wchar_t) * CHAR_BIT)",
            includes = ["#include <stddef.h>"],
            subst = True,
        ),
        checks.AC_COMPUTE_INT("SIZEOF_INT", "(int)sizeof(int)"),
        gl_checks.GL_NEXT_HEADER(
            "stdarg.h",
            name = "NEXT_STDARG_H",
            requires = ["!gl_cv_header_stdarg_h"],
        ),
        gl_checks.GL_NEXT_HEADER("limits.h"),
        checks.AC_CHECK_FUNC(
            "openat",
            define = "HAVE_OPENAT",
            subst = True,
        ),
        checks.AC_CHECK_DECL("strerror_r", subst = True),
        checks.AC_CHECK_FUNC("fchownat"),
        checks.AC_CHECK_FUNC(
            "getdelim",
            name = "_gl_cv_func_getdelim",
        ),
        checks.AC_CHECK_FUNC(
            "getrusage",
            define = "HAVE_GETRUSAGE",
            subst = "HAVE_GETRUSAGE",
        ),
    ],
)
"##;
        let port = parse_build("gnulib/m4/x", text);
        assert!(port.substs.contains("NEXT_ERRNO_H"));
        assert!(port.substs.contains("NEXT_AS_FIRST_DIRECTIVE_SYS_STAT_H"));
        assert!(port.substs.contains("BITSIZEOF_WCHAR_T"));
        assert!(!port.substs.contains("SIZEOF_INT"));
        assert!(port.substs.contains("NEXT_STDARG_H"));
        assert!(port.substs.contains("NEXT_LIMITS_H"));
        // One check, both buckets: not an ambiguity a condition has to spell out.
        assert_eq!(
            port.dual,
            set(&[
                "BITSIZEOF_WCHAR_T",
                "HAVE_OPENAT",
                "HAVE_DECL_STRERROR_R",
                "HAVE_GETRUSAGE"
            ])
        );
        assert!(port.substs.contains("HAVE_OPENAT"));
        assert!(!port.substs.contains("HAVE_FCHOWNAT"));
        // The probes behind the HAVE_* names: a condition over the name is the probe's success.
        assert_eq!(
            port.probes,
            map(&[
                ("HAVE_OPENAT", "ac_cv_func_openat"),
                ("HAVE_DECL_STRERROR_R", "ac_cv_have_decl_strerror_r"),
                ("HAVE_FCHOWNAT", "ac_cv_func_fchownat"),
                ("HAVE_GETRUSAGE", "ac_cv_func_getrusage"),
                ("HAVE_GETDELIM", "_gl_cv_func_getdelim"),
            ])
        );
        assert!(port.cache.contains("_gl_cv_func_getdelim"));
        assert!(!port.cache.contains("ac_cv_func_getdelim"));
        let index = PortIndex::new(vec![
            port,
            parse_build(
                "gnulib/m4/y",
                "autoconf(\n    name = \"y\",\n    checks = [\n        checks.AC_DEFINE(\"BITSIZEOF_WCHAR_T\", 32),\n    ],\n)\n",
            ),
        ]);
        assert!(!index.ambiguous().contains("BITSIZEOF_WCHAR_T"));
        assert_eq!(index.probes()["HAVE_OPENAT"], "ac_cv_func_openat");
        assert!(!index.plain_substs().contains("HAVE_OPENAT"));
        assert!(index.result_substs().contains("HAVE_OPENAT")); // the probe substitutes it: a result on every platform
        assert!(!index.result_substs().contains("HAVE_FCHOWNAT"));
    }

    /// A port target's name defined in a file the index does not know is the port only when gnulib-tool
    /// wrote the file (bison's m4/printf-posix-rpl.m4); a project's macro of that name is not.
    #[test]
    fn test_resolve_by_name_in_gnulib_file() {
        let port = parse_build(
            "gnulib/m4/printf-posix",
            "\"\"\"https://github.com/coreutils/gnulib/blob/abc/m4/printf-posix.m4\"\"\"\n\
             autoconf(name = \"gl_FUNC_PRINTF_POSIX\")\nautoconf(name = \"printf-posix\")",
        );
        let index = PortIndex::new(vec![port]);
        let plain = must(index.resolve("gl_FUNC_PRINTF_POSIX", Some("m4/printf-posix-rpl.m4"), false));
        assert_eq!((plain.reason, plain.exact()), (Reason::Name, false));
        let library = must(index.resolve("gl_FUNC_PRINTF_POSIX", Some("m4/printf-posix-rpl.m4"), true));
        assert_eq!(
            (library.label.as_str(), library.reason, library.exact()),
            ("//gnulib/m4/printf-posix:gl_FUNC_PRINTF_POSIX", Reason::Target, true)
        );
        assert!(index.resolve("gl_FUNC_NOTHING", Some("m4/x.m4"), true).is_none());
    }
}
