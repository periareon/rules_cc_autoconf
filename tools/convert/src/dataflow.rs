//! Symbolic evaluation of a DEFUN body's shell.
//!
//! Walks the `shparse` AST once, tracking a path condition and a symbolic value per shell
//! variable, and records
//!
//! - the condition under which every macro-call placeholder executes (what becomes
//!   `requires = [...]` or a `select()` arm), and
//! - for every variable, the ordered list of `(condition, value)` assignments (what becomes an
//!   `AC_SUBST` / `M4_VARIABLE` with `condition =`).
//!
//! Conditions are over *names*: a probe's cache variable, a shell variable set by another module
//! (`HAVE_FCHDIR`), or the host OS (`HostOs`).  Anything the pass cannot follow turns into
//! `Unknown`, never into a guess.

use std::collections::BTreeSet;
use std::fmt;
use std::rc::Rc;
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::{Captures, Regex};

use crate::shparse as sh;

/// `test "x$var" = xyes` and `test x"$var" = xyes`: a literal prefix guards against empty values.
static PREFIXED_VAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^"?([A-Za-z0-9_.-]+)"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"?$"#).expect("a valid pattern")
});

// -- conditions ----------------------------------------------------------------

/// A condition over names: a probe's cache variable, a shell variable set by another module, or
/// the build platform.  `TRUE` and `FALSE` are the constants, `Not` / `And` / `Or` the
/// connectives, `Unknown` a test the analysis could not read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Cond {
    /// The condition that always holds.
    TRUE,
    /// The condition that never holds.
    FALSE,
    /// A probe or variable is "yes"/non-zero.
    Truthy {
        /// The probe's cache variable or the shell variable.
        name: String,
    },
    /// A variable equals a literal.
    Eq {
        /// The variable.
        name: String,
        /// The literal it is compared with.
        value: String,
        /// The variable holds a literal a decisions file gave it, so a yes/no comparison stays a
        /// comparison (a probe's yes/no is its success).
        by_value: bool,
    },
    /// A variable matches a `case` pattern.
    Glob {
        /// The variable.
        name: String,
        /// The shell pattern.
        pattern: String,
    },
    /// `$host_os` (or `$host`) matches one of the patterns.
    HostOs {
        /// The shell patterns, in the `case` arm's order.
        patterns: Vec<String>,
    },
    /// `$host_cpu` (or the CPU of `$host`) matches one of the patterns.
    HostCpu {
        /// The shell patterns, in the `case` arm's order.
        patterns: Vec<String>,
    },
    /// The C compiler is GCC-compatible (`$GCC = yes`: gcc, clang, mingw).
    Gnuc,
    /// A configure option (`--enable-x` / `--with-x`) was given.
    Flag {
        /// The option's name.
        name: String,
    },
    /// A configure option has this value: "yes" for `--enable-x` / `--with-x` (or `=yes`), "no"
    /// when it was not given, any other text for `--with-x=text`.
    FlagValue {
        /// The option's name.
        name: String,
        /// The value compared with.
        value: String,
    },
    /// The negation of a condition.
    Not {
        /// The negated condition.
        cond: Box<Cond>,
    },
    /// A conjunction.
    And {
        /// The conjuncts, in order.
        conds: Vec<Cond>,
    },
    /// A disjunction.
    Or {
        /// The disjuncts, in order.
        conds: Vec<Cond>,
    },
    /// A test the analysis could not read.
    Unknown {
        /// The test's text, as reported to the user.
        text: String,
    },
}

impl Cond {
    /// `Truthy(name)`.
    pub fn truthy(name: &str) -> Cond {
        Cond::Truthy { name: name.to_string() }
    }

    /// `Eq(name, value)` (not by value).
    pub fn eq(name: &str, value: &str) -> Cond {
        Cond::Eq {
            name: name.to_string(),
            value: value.to_string(),
            by_value: false,
        }
    }

    /// `Eq(name, value, by_value=True)`.
    pub fn eq_by_value(name: &str, value: &str) -> Cond {
        Cond::Eq {
            name: name.to_string(),
            value: value.to_string(),
            by_value: true,
        }
    }

    /// `Glob(name, pattern)`.
    pub fn glob(name: &str, pattern: &str) -> Cond {
        Cond::Glob {
            name: name.to_string(),
            pattern: pattern.to_string(),
        }
    }

    /// `HostOs(patterns)`.
    pub fn host_os(patterns: &[&str]) -> Cond {
        Cond::HostOs {
            patterns: patterns.iter().map(|p| p.to_string()).collect(),
        }
    }

    /// `HostCpu(patterns)`.
    pub fn host_cpu(patterns: &[&str]) -> Cond {
        Cond::HostCpu {
            patterns: patterns.iter().map(|p| p.to_string()).collect(),
        }
    }

    /// `Flag(name)`.
    pub fn flag(name: &str) -> Cond {
        Cond::Flag { name: name.to_string() }
    }

    /// `FlagValue(name, value)`.
    pub fn flag_value(name: &str, value: &str) -> Cond {
        Cond::FlagValue {
            name: name.to_string(),
            value: value.to_string(),
        }
    }

    /// `Unknown(text)`.
    pub fn unknown(text: &str) -> Cond {
        Cond::Unknown { text: text.to_string() }
    }
}

/// The condition's Python `repr()`: `Truthy(name='x')`, `And(conds=(..., ...))`, `TRUE`.
impl fmt::Display for Cond {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Cond::TRUE => write!(f, "TRUE"),
            Cond::FALSE => write!(f, "FALSE"),
            Cond::Truthy { name } => write!(f, "Truthy(name={})", python_repr(name)),
            Cond::Eq { name, value, by_value } => write!(
                f,
                "Eq(name={}, value={}, by_value={})",
                python_repr(name),
                python_repr(value),
                if *by_value { "True" } else { "False" }
            ),
            Cond::Glob { name, pattern } => {
                write!(f, "Glob(name={}, pattern={})", python_repr(name), python_repr(pattern))
            }
            Cond::HostOs { patterns } => {
                write!(
                    f,
                    "HostOs(patterns={})",
                    python_tuple(patterns.iter().map(|p| python_repr(p)))
                )
            }
            Cond::HostCpu { patterns } => {
                write!(
                    f,
                    "HostCpu(patterns={})",
                    python_tuple(patterns.iter().map(|p| python_repr(p)))
                )
            }
            Cond::Gnuc => write!(f, "Gnuc()"),
            Cond::Flag { name } => write!(f, "Flag(name={})", python_repr(name)),
            Cond::FlagValue { name, value } => {
                write!(f, "FlagValue(name={}, value={})", python_repr(name), python_repr(value))
            }
            Cond::Not { cond } => write!(f, "Not(cond={cond})"),
            Cond::And { conds } => write!(f, "And(conds={})", python_tuple(conds.iter().map(|c| c.to_string()))),
            Cond::Or { conds } => write!(f, "Or(conds={})", python_tuple(conds.iter().map(|c| c.to_string()))),
            Cond::Unknown { text } => write!(f, "Unknown(text={})", python_repr(text)),
        }
    }
}

/// Python's `repr()` of a tuple of already rendered items: `()`, `('a',)`, `('a', 'b')`.
fn python_tuple(items: impl Iterator<Item = String>) -> String {
    let items: Vec<String> = items.collect();
    if items.len() == 1 {
        return format!("({},)", items[0]);
    }
    format!("({})", items.join(", "))
}

/// Python's `repr()` of a string: single quotes unless the text holds a single quote and no
/// double quote, backslash escapes for the quote, backslashes, `\n`, `\r`, `\t` and the other
/// ASCII controls.
pub fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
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

static ALLCAPS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]*\z").expect("a valid pattern"));
static WORD_VAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)").expect("a valid pattern")
});
/// The prefix of the shell variable standing for an option's value.
pub const OPTVAL_PREFIX: &str = "__rccac_optval_";

/// The pseudo-command whose exit status models `--enable-NAME` being given (`flag_command`).
pub static FLAG_COMMAND_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^__RCCAC_FLAG_([A-Za-z0-9_]+)__$").expect("a valid pattern"));
// AC_CACHE_VAL's cache-hit test: `if ${var+y}` (2.70+) or `test "${var+set}" = set`.
// A fresh configure run has no cache, so the commands always run.
static FATAL_CMD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:as_fn_error\b|exit\s+[1-9])").expect("a valid pattern"));
/// `as_fn_error $? "message" ...`
static FATAL_MESSAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*as_fn_error\s+\S+\s+"((?:[^"\\]|\\.)*)""#).expect("a valid pattern"));
static CACHE_HIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^"?\$\{[A-Za-z_][A-Za-z0-9_]*\+(?:y|set)\}"?$"#).expect("a valid pattern"));
/// autoconf 2.69: `if ${var+:} false`
static CACHE_HIT_CMD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\$\{[A-Za-z_][A-Za-z0-9_]*\+:\}\s+false$").expect("a valid pattern"));
// The platform variables `platform_condition` reads: the host triple's parts and AC_PROG_CC's
// verdict under its three names (`GCC` is "yes" or empty).
const HOST_VARS: [&str; 3] = ["host", "host_os", "host_cpu"];
const GNUC_VARS: [&str; 3] = ["GCC", "ac_compiler_gnu", "ac_cv_c_compiler_gnu"];

/// The pseudo-command whose exit status models `--enable-NAME` being given.
pub fn flag_command(name: &str) -> String {
    format!("__RCCAC_FLAG_{name}__")
}

/// What a `decided` predicate says of one value: a truth value or a condition (None, outside,
/// when it cannot tell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The value satisfies the predicate under this condition.
    Cond(Cond),
    /// The value satisfies the predicate, or does not.
    Bool(bool),
}

/// Conjunction with the identities applied: constants folded, nested And flattened, duplicates
/// removed; a single operand is returned as it is.
pub fn conj(conds: impl IntoIterator<Item = Cond>) -> Cond {
    connective(conds.into_iter().collect(), true)
}

/// The operands of a conjunction: none for TRUE, the condition itself when it is no `And`.
fn conjuncts(cond: &Cond) -> Vec<Cond> {
    match cond {
        Cond::TRUE => Vec::new(),
        Cond::And { conds } => conds.clone(),
        other => vec![other.clone()],
    }
}

/// Disjunction with the identities applied: constants folded, nested Or flattened, duplicates
/// removed; a single operand is returned as it is.
pub fn disj(conds: impl IntoIterator<Item = Cond>) -> Cond {
    connective(conds.into_iter().collect(), false)
}

/// `conj` (`and`) and `disj`: `identity` operands dropped, an `absorbing` one decides, nested
/// connectives of the same kind flattened, duplicates removed, a single operand returned as it is.
fn connective(conds: Vec<Cond>, and: bool) -> Cond {
    let (identity, absorbing) = if and {
        (Cond::TRUE, Cond::FALSE)
    } else {
        (Cond::FALSE, Cond::TRUE)
    };
    let mut flat: Vec<Cond> = Vec::new();
    for cond in conds {
        if cond == identity {
            continue;
        }
        if cond == absorbing {
            return absorbing;
        }
        match cond {
            Cond::And { conds } if and => flat.extend(conds),
            Cond::Or { conds } if !and => flat.extend(conds),
            other => flat.push(other),
        }
    }
    let mut unique: Vec<Cond> = Vec::new();
    for cond in flat {
        if !unique.contains(&cond) {
            unique.push(cond);
        }
    }
    // `a && !a`: never (the option blocks' `enableval` assignments, given / not given); `a || !a`:
    // always (every later assignment of `enableval` covers both branches of its option).  Not for
    // an Unknown: it stands for a test the analysis could not read, not for a proposition.
    if unique
        .iter()
        .filter(|c| !unknown_either_way(c))
        .any(|c| unique.contains(&neg(c.clone())))
    {
        return absorbing;
    }
    if unique.is_empty() {
        return identity;
    }
    if unique.len() == 1 {
        return unique.pop().expect("one operand");
    }
    if and {
        Cond::And { conds: unique }
    } else {
        Cond::Or { conds: unique }
    }
}

fn unknown_either_way(cond: &Cond) -> bool {
    match cond {
        Cond::Unknown { .. } => true,
        Cond::Not { cond } => matches!(**cond, Cond::Unknown { .. }),
        _ => false,
    }
}

/// The negation: constants swapped, a double negation removed.
pub fn neg(cond: Cond) -> Cond {
    match cond {
        Cond::TRUE => Cond::FALSE,
        Cond::FALSE => Cond::TRUE,
        Cond::Not { cond } => *cond,
        other => Cond::Not { cond: Box::new(other) },
    }
}

/// True when an `Unknown` atom is anywhere in `cond`.
pub fn has_unknown(cond: &Cond) -> bool {
    match cond {
        Cond::Unknown { .. } => true,
        Cond::Not { cond } => has_unknown(cond),
        Cond::And { conds } | Cond::Or { conds } => conds.iter().any(has_unknown),
        _ => false,
    }
}

/// The `HostOs` atoms of a condition, in order of appearance (repeats kept).
pub fn host_os_atoms(cond: &Cond) -> Vec<Cond> {
    match cond {
        Cond::HostOs { .. } => vec![cond.clone()],
        Cond::Not { cond } => host_os_atoms(cond),
        Cond::And { conds } | Cond::Or { conds } => conds.iter().flat_map(host_os_atoms).collect(),
        _ => Vec::new(),
    }
}

/// The distinct `HostCpu` atoms of a condition, in order of appearance.
pub fn host_cpu_atoms(cond: &Cond) -> Vec<Cond> {
    atoms(cond)
        .into_iter()
        .filter(|a| matches!(a, Cond::HostCpu { .. }))
        .collect()
}

/// The distinct `Gnuc` atoms of a condition, in order of appearance.
pub fn gnuc_atoms(cond: &Cond) -> Vec<Cond> {
    atoms(cond).into_iter().filter(|a| matches!(a, Cond::Gnuc)).collect()
}

/// Evaluate the `HostCpu` atoms for a concrete `$host_cpu` (None: matches nothing).
pub fn substitute_host_cpu(cond: &Cond, host_cpu: Option<&str>) -> Cond {
    map_all(cond, &|atom| match atom {
        Cond::HostCpu { patterns } => match host_cpu {
            None => Cond::FALSE,
            Some(cpu) => constant(patterns.iter().any(|p| fnmatchcase(cpu, p))),
        },
        other => other.clone(),
    })
}

/// Evaluate the `Gnuc` atoms for a concrete compiler.
pub fn substitute_gnuc(cond: &Cond, gnuc: bool) -> Cond {
    map_all(cond, &|atom| {
        if matches!(atom, Cond::Gnuc) {
            constant(gnuc)
        } else {
            atom.clone()
        }
    })
}

/// A `$host` pattern (`x86_64-*-linux*`, `*-apple-darwin*`, `i?86-*`) as CPU and OS atoms; the
/// vendor field is ignored.
pub fn host_condition(pattern: &str) -> Cond {
    let parts: Vec<&str> = pattern.split('-').collect();
    let (cpu, os) = if parts.len() >= 3 {
        (parts[0].to_string(), parts[2..].join("-"))
    } else if parts.len() == 2 {
        (parts[0].to_string(), parts[1].to_string())
    } else {
        ("*".to_string(), pattern.to_string())
    };
    conj([
        if cpu == "*" || cpu.is_empty() {
            Cond::TRUE
        } else {
            Cond::HostCpu { patterns: vec![cpu] }
        },
        if os == "*" || os.is_empty() {
            Cond::TRUE
        } else {
            Cond::HostOs { patterns: vec![os] }
        },
    ])
}

/// `cond` with every atom replaced by `f(atom)` (constants and connectives kept).
fn map_all(cond: &Cond, f: &dyn Fn(&Cond) -> Cond) -> Cond {
    match cond {
        Cond::Not { cond } => neg(map_all(cond, f)),
        Cond::And { conds } => conj(conds.iter().map(|c| map_all(c, f))),
        Cond::Or { conds } => disj(conds.iter().map(|c| map_all(c, f))),
        Cond::TRUE | Cond::FALSE => cond.clone(),
        atom => f(atom),
    }
}

/// `TRUE` for true, `FALSE` for false.
fn constant(value: bool) -> Cond {
    if value { Cond::TRUE } else { Cond::FALSE }
}

/// Evaluate the `HostOs` atoms for a concrete `$host_os` (None: matches nothing).
pub fn substitute_host_os(cond: &Cond, host_os: Option<&str>) -> Cond {
    map_all(cond, &|atom| match atom {
        Cond::HostOs { patterns } => match host_os {
            None => Cond::FALSE,
            Some(os) => constant(patterns.iter().any(|p| fnmatchcase(os, p))),
        },
        other => other.clone(),
    })
}

/// `cond` with the host patterns `os` and `cpu` reject taken out of its `HostOs` / `HostCpu`
/// atoms; an atom left without a pattern is false.
pub fn retain_host_patterns(cond: &Cond, os: &dyn Fn(&str) -> bool, cpu: &dyn Fn(&str) -> bool) -> Cond {
    let kept = |patterns: &[String], keep: &dyn Fn(&str) -> bool| -> Vec<String> {
        patterns.iter().filter(|pattern| keep(pattern)).cloned().collect()
    };
    map_all(cond, &|atom| match atom {
        Cond::HostOs { patterns } => match kept(patterns, os) {
            patterns if patterns.is_empty() => Cond::FALSE,
            patterns => Cond::HostOs { patterns },
        },
        Cond::HostCpu { patterns } => match kept(patterns, cpu) {
            patterns if patterns.is_empty() => Cond::FALSE,
            patterns => Cond::HostCpu { patterns },
        },
        other => other.clone(),
    })
}

/// `cond` with every variable atom (Truthy, Eq, Glob) replaced by `f(atom)`.
pub fn map_atoms(cond: &Cond, f: &dyn Fn(&Cond) -> Cond) -> Cond {
    map_all(cond, &|atom| match atom {
        Cond::Truthy { .. } | Cond::Eq { .. } | Cond::Glob { .. } => f(atom),
        other => other.clone(),
    })
}

/// True when an atom of `cond` tests the variable `name`.
pub fn mentions(cond: &Cond, name: &str) -> bool {
    match cond {
        Cond::Truthy { name: n } | Cond::Eq { name: n, .. } | Cond::Glob { name: n, .. } => n == name,
        Cond::Not { cond } => mentions(cond, name),
        Cond::And { conds } | Cond::Or { conds } => conds.iter().any(|c| mentions(c, name)),
        _ => false,
    }
}

/// Evaluate the atoms over `name` as if the variable were empty.
pub fn substitute_empty(cond: &Cond, name: &str) -> Cond {
    substitute_unset(cond, &|other| other == name)
}

/// Evaluate the atoms over every variable `is_unset` accepts as if it were empty: what an unset
/// shell variable is to configure.
pub fn substitute_unset(cond: &Cond, is_unset: &dyn Fn(&str) -> bool) -> Cond {
    match cond {
        Cond::Truthy { name } => {
            if is_unset(name) {
                Cond::FALSE
            } else {
                cond.clone()
            }
        }
        Cond::Eq { name, value, .. } => {
            if is_unset(name) {
                constant(value.is_empty())
            } else {
                cond.clone()
            }
        }
        Cond::Glob { name, pattern } => {
            if is_unset(name) {
                constant(fnmatchcase("", pattern))
            } else {
                cond.clone()
            }
        }
        Cond::Not { cond } => neg(substitute_unset(cond, is_unset)),
        Cond::And { conds } => conj(conds.iter().map(|c| substitute_unset(c, is_unset))),
        Cond::Or { conds } => disj(conds.iter().map(|c| substitute_unset(c, is_unset))),
        _ => cond.clone(),
    }
}

/// The `Flag` and `FlagValue` atoms of a condition (configure options).
pub fn flag_atoms(cond: &Cond) -> Vec<Cond> {
    atoms(cond)
        .into_iter()
        .filter(|a| matches!(a, Cond::Flag { .. } | Cond::FlagValue { .. }))
        .collect()
}

/// The names of the options a condition's `Flag` / `FlagValue` atoms test, in order of
/// appearance.
pub fn option_names(cond: &Cond) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for atom in flag_atoms(cond) {
        if let Cond::Flag { name } | Cond::FlagValue { name, .. } = atom
            && !out.contains(&name)
        {
            out.push(name);
        }
    }
    out
}

/// Evaluate the atoms of option `name` for one configure invocation: `value` is the value the
/// option was given, None when it was not given.  Which invocations a select() arm stands for is
/// `lower.flag_arms`'s business: an arm is the conditions' value over all of them.
pub fn substitute_option(cond: &Cond, name: &str, value: Option<&str>) -> Cond {
    map_all(cond, &|atom| match atom {
        Cond::Flag { name: n } if n == name => constant(value.is_some()),
        Cond::FlagValue { name: n, value: v } if n == name => match value {
            None => constant(v == "no"),
            Some(given) => constant(v == given),
        },
        other => other.clone(),
    })
}

// -- values ----------------------------------------------------------------------

/// A shell variable's symbolic value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Value {
    /// A known literal.
    Lit {
        /// The literal's text.
        text: String,
    },
    /// The result of a check (a cache variable bound to a Bazel check name).
    Probe {
        /// The cache variable.
        name: String,
    },
    /// A variable this body never assigns (set by another module).
    Ref {
        /// The variable.
        name: String,
    },
    /// A value the analysis cannot follow.
    UnknownValue {
        /// The word's text.
        text: String,
    },
    /// A directory of the host the script's search found a header under (`use_openssl=$d` inside
    /// `if test -f $d/include/openssl/opensslv.h`): some absolute path, so never empty and never
    /// one of the words an option takes (`yes`, `no`, `auto`).
    HostDir {
        /// The word's text.
        text: String,
    },
}

/// `$var = text` for a host directory: false for a word that is not a path, unknown for a path.
fn host_dir_equals(text: &str) -> Option<Verdict> {
    (!text.starts_with('/')).then_some(Verdict::Bool(false))
}

/// `case $var in patterns)` for a host directory: false when every pattern is a plain word that
/// is not a path, unknown otherwise.
fn host_dir_matches(patterns: &[String]) -> Option<Verdict> {
    patterns
        .iter()
        .all(|pattern| !pattern.starts_with('/') && !pattern.contains(['*', '?', '[']))
        .then_some(Verdict::Bool(false))
}

impl Value {
    /// `Lit(text)`.
    pub fn lit(text: &str) -> Value {
        Value::Lit { text: text.to_string() }
    }

    /// `Probe(name)`.
    pub fn probe(name: &str) -> Value {
        Value::Probe { name: name.to_string() }
    }

    /// `Ref(name)`.
    pub fn reference(name: &str) -> Value {
        Value::Ref { name: name.to_string() }
    }

    /// `UnknownValue(text)`.
    pub fn unknown(text: &str) -> Value {
        Value::UnknownValue { text: text.to_string() }
    }
}

/// One assignment of a shell variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    /// The path condition under which it runs.
    pub cond: Cond,
    /// The value assigned.
    pub value: Value,
    /// The assignment as written.
    pub text: String,
}

/// What one symbolic pass over a body found.
#[derive(Debug, Clone, Default)]
pub struct Analysis {
    /// Placeholder id -> the path condition under which the call runs.
    pub guards: IndexMap<u64, Cond>,
    /// Variable -> its assignments, in order.
    pub assigns: IndexMap<String, Vec<Assignment>>,
    /// Variables in first-assignment order.
    pub order: Vec<String>,
    /// Every `for` loop: the path condition it runs under and the words it iterates over, as
    /// written (`for lib in -lterminfo -ltermcap -lncurses`).  The body is not followed.
    pub loops: Vec<(Cond, String)>,
    /// Constructs the walk did not follow, as reported to the user.
    pub unknowns: Vec<String>,
    /// The ids the caller put in the text.
    pub placeholders: IndexSet<u64>,
    /// The script's own `AC_MSG_ERROR`s already expanded in the shell (`as_fn_error $? "message"`),
    /// with the path condition each stops configure on: the translator reads the ones over a result
    /// it models (a standard check's failure).
    pub aborts: Vec<(Cond, String)>,
    /// The `aborts` (by position) every enclosing test of which reads configure options and
    /// nothing else (`option_test`): the path condition is the script's own words on them.
    pub option_aborts: IndexSet<usize>,
    /// The placeholders (`guards`) reached the same way.
    pub option_guards: IndexSet<u64>,
    /// The pass itself, to evaluate further tests against the final state (`with_evaluator`).
    pub evaluator: Option<Box<Evaluator>>,
    /// Assignments made by the macros this body expands in place (translate's `settle`), under the
    /// calls' conditions: what an AC_SUBST'd variable the body itself never assigns is set to.
    pub inherited: IndexMap<String, Vec<Assignment>>,
    /// The literal values the pass was seeded with for the variables the body's own program
    /// lookups (AC_CHECK_PROG, AC_PATH_PROG...) set: the decisions' stand-ins, which win over the
    /// lookups' own expansion.  The translator reads them back when a `$var` stands for a program.
    pub program_literals: IndexMap<String, String>,
}

impl Analysis {
    /// The assignments of `name`, in order (none when the body never assigns it).
    pub fn decisions(&self, name: &str) -> &[Assignment] {
        self.assigns.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Run `f` on the pass that produced this analysis, the analysis' own records (assignments,
    /// `inherited`) in the pass's view for the duration: in Python the two objects share state;
    /// here the records move into the evaluator while `f` runs and back afterwards.  None when no
    /// pass produced the analysis.
    pub fn with_evaluator<R>(&mut self, f: impl FnOnce(&mut Evaluator) -> R) -> Option<R> {
        let mut evaluator = self.evaluator.take()?;
        std::mem::swap(&mut evaluator.analysis, self);
        let result = f(&mut evaluator);
        std::mem::swap(&mut evaluator.analysis, self);
        self.evaluator = Some(evaluator);
        Some(result)
    }
}

/// `$host_os`, `$host_cpu`, `$host` and `$GCC` are facts of the build platform and compiler, not
/// shell state: their tests become platform atoms.
fn platform_condition(var: &str, patterns: &[String]) -> Option<Cond> {
    if var == "host_os" {
        return Some(Cond::HostOs {
            patterns: patterns.to_vec(),
        });
    }
    if var == "host_cpu" {
        return Some(Cond::HostCpu {
            patterns: patterns.to_vec(),
        });
    }
    if var == "host" {
        return Some(disj(patterns.iter().map(|p| host_condition(p))));
    }
    if GNUC_VARS.contains(&var) {
        if patterns.iter().all(|p| YES.contains(&p.as_str())) {
            return Some(Cond::Gnuc);
        }
        if patterns.iter().all(|p| NO.contains(&p.as_str()) || p.is_empty()) {
            return Some(neg(Cond::Gnuc));
        }
        return Some(Cond::unknown(&format!("test ${var} = {}", patterns.join("|"))));
    }
    None
}

/// A variable configure sets from an option of its command line.
static OPTION_VARIABLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:(?:enable|with)_\w+|enableval|withval)\z").expect("a valid pattern"));

/// The word expands configure option variables (`$enable_x`, `$with_x`) and nothing the
/// analysis cannot follow.
fn option_word(word: &sh::Word) -> bool {
    !word.unknown && word.vars.iter().all(|name| OPTION_VARIABLE_RE.is_match(name))
}

/// The test reads configure options and nothing else, as written: a variable the script computes
/// (`test $want_cxx = no`) may be assigned where the walk does not reach (a loop's body, a
/// macro's argument), so the value the analysis folds it to is not the script's word.
fn option_test(expr: &sh::Expr) -> bool {
    match expr {
        sh::Expr::Not(not) => option_test(&not.expr),
        sh::Expr::And(and) => and.exprs.iter().all(option_test),
        sh::Expr::Or(or) => or.exprs.iter().all(option_test),
        sh::Expr::TestEq(test) => option_word(&test.lhs) && option_word(&test.rhs),
        sh::Expr::TestUnary(test) => ["-n", "-z"].contains(&test.op.as_str()) && option_word(&test.arg),
        sh::Expr::CmdExpr(cmd) => cmd.placeholder.is_none() && FLAG_COMMAND_RE.is_match(cmd.text.trim()),
        sh::Expr::UnknownExpr(_) => false,
    }
}

/// `test -f "${d}/include/zlib.h"`: the script looking for a header under a directory of the
/// host; the variable and the header.
static HOST_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^test -[fres] "?\$\{?(\w+)\}?"?/include/([\w./+-]+)"?$"#).expect("a valid pattern"));

/// The headers a condition's host searches look for (`host_header` atoms), in order.
pub fn host_headers(cond: &Cond) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for atom in atoms(cond) {
        if let Cond::Unknown { text } = &atom
            && let Some(captures) = HOST_HEADER_RE.captures(text)
            && !out.contains(&captures[2].to_string())
        {
            out.push(captures[2].to_string());
        }
    }
    out
}

/// `cond` with the host searches for the headers `found` names taken as successful: BIND's
/// `for d in /usr /usr/local; do if test -f "${d}/include/zlib.h"` asks the host for what a
/// module provides here.  The test holds, and so does being in the loop over the directories
/// it reads its variable from.
pub fn substitute_host_headers(cond: &Cond, found: &dyn Fn(&str) -> bool) -> Cond {
    let mut loops: Vec<String> = Vec::new();
    for atom in atoms(cond) {
        if let Cond::Unknown { text } = &atom
            && let Some(captures) = HOST_HEADER_RE.captures(text)
            && found(&captures[2])
        {
            loops.push(format!("for {}", &captures[1]));
        }
    }
    if loops.is_empty() {
        return cond.clone();
    }
    map_all(cond, &|atom| match atom {
        Cond::Unknown { text } if loops.contains(text) => Cond::TRUE,
        Cond::Unknown { text } if HOST_HEADER_RE.captures(text).is_some_and(|c| found(&c[2])) => Cond::TRUE,
        other => other.clone(),
    })
}

/// `cond` with the tests of a package's link flags (`test -n "$X_LIBS"`, after a
/// PKG_CHECK_MODULES([X]) the registry answers) read as `found` says: the condition the
/// package was looked for under, since pkg-config's answer is non-empty exactly there.
pub fn substitute_package_libs(cond: &Cond, found: &dyn Fn(&str) -> Option<Cond>) -> Cond {
    map_all(cond, &|atom| match atom {
        Cond::Unknown { text } => text
            .strip_prefix("test -n $")
            .and_then(found)
            .unwrap_or_else(|| atom.clone()),
        other => other.clone(),
    })
}

/// The value is a configure option's (`$__rccac_optval_x`).
fn is_option_value(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Ref { name }) if name.starts_with(OPTVAL_PREFIX))
}

fn option_match(value: &Value, patterns: &[String]) -> Option<Cond> {
    let Value::Ref { name } = value else {
        return None;
    };
    if !name.starts_with(OPTVAL_PREFIX) {
        return None;
    }
    let mut conds: Vec<Cond> = Vec::new();
    for pattern in patterns {
        if pattern.contains(['*', '?', '['])
            && !["*yes", "yes*", "*yes*", "*no", "no*", "*no*"].contains(&pattern.as_str())
        {
            return None;
        }
        conds.push(option_value(name, pattern.trim_matches('*')));
    }
    Some(disj(conds))
}

/// `case $var in patterns)` over a probe's result or another module's variable (`name`).
fn symbol_match(name: &str, patterns: &[String]) -> Cond {
    let mut conds: Vec<Cond> = Vec::new();
    for pattern in patterns {
        let pattern = pattern.as_str();
        if pattern == "*" {
            return Cond::TRUE;
        }
        if ["*yes", "yes", "yes*", "*yes*"].contains(&pattern) {
            conds.push(Cond::truthy(name));
        } else if ["*no", "no", "no*", "*no*"].contains(&pattern) {
            conds.push(neg(Cond::truthy(name)));
        } else if !pattern.contains(['*', '?', '[']) {
            conds.push(Cond::eq(name, pattern));
        } else {
            conds.push(Cond::glob(name, pattern));
        }
    }
    disj(conds)
}

/// `test "$with_x" = text` on an option's value.
fn option_value(optval: &str, text: &str) -> Cond {
    let name = &optval[OPTVAL_PREFIX.len()..];
    if text.is_empty() {
        // An option's value is never empty once given: `yes|'')` names the option not given,
        // which the paths around the value already cover.
        return Cond::FALSE;
    }
    if YES.contains(&text) {
        return Cond::flag_value(name, "yes");
    }
    if NO.contains(&text) {
        return Cond::flag_value(name, "no");
    }
    Cond::flag_value(name, text)
}

/// The distinct atoms of a condition, constants excluded, in order of appearance.
pub fn atoms(cond: &Cond) -> Vec<Cond> {
    let mut out: Vec<Cond> = Vec::new();
    atoms_of(cond, &mut out);
    out
}

fn atoms_of(cond: &Cond, out: &mut Vec<Cond>) {
    match cond {
        Cond::Not { cond } => atoms_of(cond, out),
        Cond::And { conds } | Cond::Or { conds } => {
            for sub in conds {
                atoms_of(sub, out);
            }
        }
        Cond::TRUE | Cond::FALSE => {}
        atom => {
            if !out.contains(atom) {
                out.push(atom.clone());
            }
        }
    }
}

/// The truth value of `cond` under `values`, a truth value per atom.
pub fn evaluate(cond: &Cond, values: &IndexMap<Cond, bool>) -> bool {
    match cond {
        Cond::TRUE => true,
        Cond::FALSE => false,
        Cond::Not { cond } => !evaluate(cond, values),
        Cond::And { conds } => conds.iter().all(|c| evaluate(c, values)),
        Cond::Or { conds } => conds.iter().any(|c| evaluate(c, values)),
        atom => *values.get(atom).expect("a truth value for every atom of the condition"),
    }
}

/// True when `cond` holds for every valuation of its atoms (small conds only).
///
/// An option's atoms are not independent: it is either not given, or given with exactly one
/// value (one of those the condition names, or plain `yes`); those are the valuations enumerated
/// for it.  `--disable-x` is read as the option not given, which is what a script that only
/// tests the option's variable sees.
pub fn tautology(cond: &Cond) -> bool {
    holds_throughout(cond, false)
}

/// `tautology` with `--disable-x` as an invocation of its own: the option given, with the value
/// `no`.  A script that copies the value (`opt=$enableval` over a default of `yes`) tells it
/// from the option not given.
pub fn tautology_with_disabled(cond: &Cond) -> bool {
    holds_throughout(cond, true)
}

/// Whether `cond` holds for every valuation; `disabled` adds each option given as `no`.
fn holds_throughout(cond: &Cond, disabled: bool) -> bool {
    if has_unknown(cond) {
        return false;
    }
    let names = option_names(cond);
    if let Some(name) = names.first() {
        let mut values: BTreeSet<String> = flag_atoms(cond)
            .into_iter()
            .filter_map(|a| match a {
                Cond::FlagValue { name: n, value } if &n == name => Some(value),
                _ => None,
            })
            .collect();
        values.insert("yes".to_string());
        if disabled {
            values.insert("no".to_string());
        } else {
            values.remove("no");
        }
        return holds_throughout(&substitute_option(cond, name, None), disabled)
            && values
                .iter()
                .all(|value| holds_throughout(&substitute_option(cond, name, Some(value)), disabled));
    }
    let atom_list = atoms(cond);
    if atom_list.len() > 12 {
        return false;
    }
    (0..(1u32 << atom_list.len())).all(|bits| {
        let values: IndexMap<Cond, bool> = atom_list
            .iter()
            .enumerate()
            .map(|(i, atom)| (atom.clone(), (bits >> i) & 1 == 1))
            .collect();
        evaluate(cond, &values)
    })
}

// -- fnmatch ---------------------------------------------------------------------

/// One element of a compiled shell pattern (Python's `fnmatch.translate`).
enum GlobToken {
    /// `*`: any run of characters.
    Star,
    /// `?`: any one character.
    Any,
    /// One literal character.
    Char(char),
    /// `[...]`: one character of the set (or outside it).
    Class {
        /// `[!...]`: the complement.
        negated: bool,
        /// The literal characters.
        chars: Vec<char>,
        /// The `a-z` ranges, inclusive.
        ranges: Vec<(char, char)>,
    },
    /// A bracket expression that reduced to the empty set: never matches.
    Never,
}

/// Python's `fnmatch.fnmatchcase`: whether `name` matches the shell pattern `pat`, case kept,
/// following `fnmatch.translate`'s reading of bracket expressions (`[!x]`, `[]x]`, ranges, an
/// unterminated `[` as a literal).
pub fn fnmatchcase(name: &str, pat: &str) -> bool {
    let tokens = translate(pat);
    if tokens.iter().any(|t| matches!(t, GlobToken::Never)) {
        return false;
    }
    let chars: Vec<char> = name.chars().collect();
    glob_match(&tokens, &chars)
}

/// The tokens of a shell pattern, bracket expressions read as Python's `fnmatch.translate` reads
/// them.
fn translate(pat: &str) -> Vec<GlobToken> {
    let pat: Vec<char> = pat.chars().collect();
    let n = pat.len();
    let mut res: Vec<GlobToken> = Vec::new();
    let mut i = 0;
    while i < n {
        let c = pat[i];
        i += 1;
        match c {
            '*' => res.push(GlobToken::Star),
            '?' => res.push(GlobToken::Any),
            '[' => {
                let mut j = i;
                if j < n && pat[j] == '!' {
                    j += 1;
                }
                if j < n && pat[j] == ']' {
                    j += 1;
                }
                while j < n && pat[j] != ']' {
                    j += 1;
                }
                if j >= n {
                    res.push(GlobToken::Char('['));
                } else {
                    res.push(bracket(&pat, i, j));
                    i = j + 1;
                }
            }
            other => res.push(GlobToken::Char(other)),
        }
    }
    res
}

/// The class of the bracket expression `pat[i..j]` (between `[` and `]`): Python's chunking on
/// `-`, empty ranges removed, a leading `!` negating.
fn bracket(pat: &[char], i: usize, j: usize) -> GlobToken {
    let stuff = &pat[i..j];
    let chunks: Vec<Vec<char>> = if !stuff.contains(&'-') {
        vec![stuff.to_vec()]
    } else {
        let mut chunks: Vec<Vec<char>> = Vec::new();
        let mut start = i;
        let mut k = if pat[i] == '!' { i + 2 } else { i + 1 };
        loop {
            let found = if k < j {
                pat[k..j].iter().position(|&c| c == '-').map(|p| p + k)
            } else {
                None
            };
            let Some(found) = found else {
                break;
            };
            chunks.push(pat[start..found].to_vec());
            start = found + 1;
            k = found + 3;
        }
        let chunk = &pat[start..j];
        if !chunk.is_empty() {
            chunks.push(chunk.to_vec());
        } else if let Some(last) = chunks.last_mut() {
            last.push('-');
        }
        // Remove empty ranges -- invalid in RE.
        let mut k = chunks.len() - 1;
        while k > 0 {
            // NOTE(port): Python indexes `chunks[k-1][-1]` and raises IndexError on an empty
            // chunk (only reachable through earlier merges); such a pattern is read as no range.
            let merge = match (chunks[k - 1].last(), chunks[k].first()) {
                (Some(prev), Some(next)) => prev > next,
                _ => false,
            };
            if merge {
                let mut merged = chunks[k - 1][..chunks[k - 1].len() - 1].to_vec();
                merged.extend_from_slice(&chunks[k][1..]);
                chunks[k - 1] = merged;
                chunks.remove(k);
            }
            k -= 1;
        }
        chunks
    };
    // The joined text Python puts between the brackets, before escaping.
    let joined: Vec<char> = chunks.iter().enumerate().fold(Vec::new(), |mut acc, (index, chunk)| {
        if index > 0 {
            acc.push('-');
        }
        acc.extend_from_slice(chunk);
        acc
    });
    if joined.is_empty() {
        return GlobToken::Never;
    }
    if joined == ['!'] {
        return GlobToken::Any;
    }
    let negated = joined[0] == '!';
    let mut chars: Vec<char> = Vec::new();
    let mut ranges: Vec<(char, char)> = Vec::new();
    let last_index = chunks.len() - 1;
    for (index, chunk) in chunks.iter().enumerate() {
        let mut body: &[char] = chunk;
        if index == 0 && negated {
            body = &body[1..];
        }
        // The join hyphens are ranges: a chunk's first character ends the previous chunk's
        // range, its last one starts the next (a `-` beside the `!` or at the ends is literal).
        if index > 0 {
            let previous: &[char] = if index == 1 && negated {
                &chunks[0][1..]
            } else {
                &chunks[index - 1]
            };
            match (previous.last(), body.first()) {
                (Some(lo), Some(hi)) => {
                    ranges.push((*lo, *hi));
                    body = &body[1..];
                }
                _ => chars.push('-'),
            }
        }
        if index < last_index && !body.is_empty() {
            body = &body[..body.len() - 1];
        }
        chars.extend_from_slice(body);
    }
    GlobToken::Class { negated, chars, ranges }
}

/// Whether `chars` matches `tokens` entirely (the classic star backtracking).
fn glob_match(tokens: &[GlobToken], chars: &[char]) -> bool {
    let (mut ti, mut ci) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ci < chars.len() {
        if ti < tokens.len() {
            match &tokens[ti] {
                GlobToken::Star => {
                    star = Some((ti, ci));
                    ti += 1;
                    continue;
                }
                token if token_matches(token, chars[ci]) => {
                    ti += 1;
                    ci += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((star_ti, star_ci)) => {
                ti = star_ti + 1;
                ci = star_ci + 1;
                star = Some((star_ti, star_ci + 1));
            }
            None => return false,
        }
    }
    while ti < tokens.len() && matches!(tokens[ti], GlobToken::Star) {
        ti += 1;
    }
    ti == tokens.len()
}

/// Whether one character matches a single-character token.
fn token_matches(token: &GlobToken, c: char) -> bool {
    match token {
        GlobToken::Any => true,
        GlobToken::Char(expected) => *expected == c,
        GlobToken::Class { negated, chars, ranges } => {
            let inside = chars.contains(&c) || ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi);
            inside != *negated
        }
        GlobToken::Star | GlobToken::Never => false,
    }
}

// -- the walk --------------------------------------------------------------------

/// Cache variables gnulib sets from `--enable-cross-guesses`: their defaults.
pub const CROSS_GUESS_DEFAULTS: [(&str, &str); 4] = [
    ("gl_cross_guess_normal", "guessing no"),
    ("gl_cross_guess_inverted", "guessing yes"),
    // The checks run against the target toolchain, as configure run natively
    // on the target would.
    ("cross_compiling", "no"),
    // configure's own PATH separator; `;` only on DJGPP and the like (make's
    // `test "$PATH_SEPARATOR" = ';'`).
    ("PATH_SEPARATOR", ":"),
];

/// Values a probe cache variable takes for success; everything else is a plain string.
pub const YES: [&str; 2] = ["yes", "guessing yes"];
/// Values a probe cache variable takes for failure.
pub const NO: [&str; 2] = ["no", "guessing no"];

/// The caller's word on which unbound variables are empty where the body does not assign them
/// (`Evaluator::unset_empty`).
pub type UnsetEmpty = Rc<dyn Fn(&str) -> bool>;

/// One symbolic pass; `bindings` seeds variables (probe results, defaults).
#[derive(Clone)]
pub struct Evaluator {
    /// The current value per variable; None: conditional/unknown.
    pub state: IndexMap<String, Option<Value>>,
    /// Whether a variable nothing bound before the body ran is empty on the paths the body does
    /// not assign it (what an unset shell variable is to `test`); the caller knows which variables
    /// the script around the body, or the environment, may have set.
    pub unset_empty: Option<UnsetEmpty>,
    /// Variables whose binding stands whatever the body assigns them: the cache variable of a
    /// compiler-option test (`pa_cv_CFLAGS__Wall=yes` before the probe that may reset it), which
    /// the toolchain decides, not the shell around the probe.
    pub pinned: IndexSet<String>,
    /// Placeholders of AC_MSG_ERROR: the paths reaching them end configure, so a variable assigned
    /// on every other path counts as assigned on every path (`decided`).
    pub fatal: IndexSet<u64>,
    /// The path conditions that end configure.
    pub fatal_paths: Vec<Cond>,
    /// Variables a decisions file gives a literal (`probe:gzip_cv_assembler` = "no"):
    /// `test $var = yes` compares the value, where a probe's yes/no is its success.
    pub by_value: IndexSet<String>,
    /// Variables other modules provide with the words GNU assigns (a port's M4_VARIABLE such as
    /// gl_cv_have_unlimited_file_name_length): compared by value when this body does not assign
    /// them itself; its own assignments (gl_INIT's `GL_GENERATE_X=false`) still decide.
    pub value_words: IndexSet<String>,
    /// The last conditional assignment per variable.
    pub branch_state: IndexMap<String, (Cond, Value)>,
    /// The path condition of the statement being evaluated.
    pub path: Cond,
    /// What the pass found (empty while the analysis holds the records: `Analysis::with_evaluator`).
    pub analysis: Analysis,
    /// The variables bound before the body ran.
    pub bound: IndexSet<String>,
    /// How many of the tests around the statement being evaluated read something besides the
    /// configure options (`option_test`).
    pub indirect: usize,
}

impl fmt::Debug for Evaluator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Evaluator")
            .field("state", &self.state)
            .field("unset_empty", &self.unset_empty.as_ref().map(|_| "<fn>"))
            .field("pinned", &self.pinned)
            .field("fatal", &self.fatal)
            .field("fatal_paths", &self.fatal_paths)
            .field("by_value", &self.by_value)
            .field("value_words", &self.value_words)
            .field("branch_state", &self.branch_state)
            .field("path", &self.path)
            .field("analysis", &self.analysis)
            .field("bound", &self.bound)
            .field("indirect", &self.indirect)
            .finish()
    }
}

impl Default for Evaluator {
    fn default() -> Self {
        Evaluator::new(IndexMap::new())
    }
}

impl Evaluator {
    /// A pass seeded with `bindings` (probe results, defaults) and the cross-guess defaults; the
    /// other seeds come through the `with_*` methods.
    pub fn new(bindings: IndexMap<String, Value>) -> Self {
        let mut state: IndexMap<String, Option<Value>> =
            bindings.into_iter().map(|(name, value)| (name, Some(value))).collect();
        for (name, value) in CROSS_GUESS_DEFAULTS {
            state.entry(name.to_string()).or_insert_with(|| Some(Value::lit(value)));
        }
        let bound: IndexSet<String> = state.keys().cloned().collect();
        Evaluator {
            state,
            unset_empty: None,
            pinned: IndexSet::new(),
            fatal: IndexSet::new(),
            fatal_paths: Vec::new(),
            by_value: IndexSet::new(),
            value_words: IndexSet::new(),
            branch_state: IndexMap::new(),
            path: Cond::TRUE,
            analysis: Analysis::default(),
            bound,
            indirect: 0,
        }
    }

    /// The variables a decisions file gives a literal.
    pub fn with_by_value(mut self, by_value: IndexSet<String>) -> Self {
        self.by_value = by_value;
        self
    }

    /// The variables other modules provide with the words GNU assigns.
    pub fn with_value_words(mut self, value_words: IndexSet<String>) -> Self {
        self.value_words = value_words;
        self
    }

    /// The placeholders of AC_MSG_ERROR.
    pub fn with_fatal(mut self, fatal: IndexSet<u64>) -> Self {
        self.fatal = fatal;
        self
    }

    /// The variables whose binding stands whatever the body assigns them.
    pub fn with_pinned(mut self, pinned: IndexSet<String>) -> Self {
        self.pinned = pinned;
        self
    }

    /// Which unbound variables are empty where the body does not assign them.
    pub fn with_unset_empty(mut self, unset_empty: impl Fn(&str) -> bool + 'static) -> Self {
        self.unset_empty = Some(Rc::new(unset_empty));
        self
    }

    /// Walk `seq` and return what was found, the pass itself attached (`Analysis::evaluator`).
    pub fn run(mut self, seq: &sh::Seq) -> Analysis {
        self.seq(seq, &Cond::TRUE);
        // What is evaluated afterwards stands at the end of the body, not in its last branch.
        self.path = Cond::TRUE;
        let mut analysis = std::mem::take(&mut self.analysis);
        analysis.evaluator = Some(Box::new(self));
        analysis
    }

    /// Evaluate a test against the state at the end of the body.
    pub fn condition_of(&mut self, expr: &sh::Expr, path: Cond) -> Cond {
        self.path = path;
        self.expr(expr)
    }

    // statements

    /// Walk the statements of `seq` under the path condition `path`.
    pub fn seq(&mut self, seq: &sh::Seq, path: &Cond) {
        for stmt in &seq.stmts {
            self.stmt(stmt, path);
        }
    }

    /// Walk one statement under the path condition `path`: assignments record their value and
    /// condition, placeholders (macro calls) record `path` as their guard, if / case split the
    /// path, loops and constructs the parser did not follow are reported and their bodies walked
    /// under an Unknown condition.
    pub fn stmt(&mut self, stmt: &sh::Stmt, path: &Cond) {
        self.path = path.clone();
        match stmt {
            sh::Stmt::Seq(seq) => self.seq(seq, path),
            sh::Stmt::Placeholder(placeholder) => {
                self.analysis.guards.insert(placeholder.node_id, path.clone());
                if self.indirect == 0 {
                    self.analysis.option_guards.insert(placeholder.node_id);
                }
                if self.fatal.contains(&placeholder.node_id) {
                    self.fatal_paths.push(path.clone());
                }
            }
            sh::Stmt::Assign(assign) => self.assign(assign, path),
            sh::Stmt::If(statement) => self.if_statement(statement, path),
            sh::Stmt::Case(statement) => self.case_statement(statement, path),
            sh::Stmt::For(statement) => {
                self.analysis.unknowns.push(format!("for {} in ...", statement.var));
                let words: Vec<&str> = statement.words.iter().map(|word| word.text.as_str()).collect();
                self.analysis.loops.push((path.clone(), words.join(" ")));
                let body_path = conj([path.clone(), Cond::unknown(&format!("for {}", statement.var))]);
                self.indirect += 1;
                self.seq(&statement.body, &body_path);
                self.indirect -= 1;
            }
            sh::Stmt::Unknown(unknown) => {
                self.analysis
                    .unknowns
                    .push(unknown.text.trim().split('\n').next().unwrap_or("").to_string());
            }
            sh::Stmt::Cmd(cmd) if FATAL_CMD_RE.is_match(&cmd.text) => {
                // `as_fn_error $? "..."`: AC_MSG_ERROR already expanded (inside AS_IF, an else
                // branch): configure stops here, like a fatal placeholder.
                self.fatal_paths.push(path.clone());
                let message = FATAL_MESSAGE_RE
                    .captures(&cmd.text)
                    .map(|m| m[1].to_string())
                    .unwrap_or_default();
                if self.indirect == 0 {
                    self.analysis.option_aborts.insert(self.analysis.aborts.len());
                }
                self.analysis.aborts.push((path.clone(), message));
            }
            // Cmd: no effect on the variables we track.
            sh::Stmt::Cmd(_) => {}
        }
    }

    /// Record an assignment in the variable's decision list as (path, value). An unconditional
    /// assignment also sets the current value; a conditional one voids it, so a later test consults
    /// the decision list (`decided`) instead of a single symbol.
    pub fn assign(&mut self, stmt: &sh::Assign, path: &Cond) {
        let mut value = self.value(&stmt.value);
        if let Some(var) = stmt.value.single_var()
            && matches!(&value, Value::UnknownValue { .. } | Value::Ref { .. })
            && atoms(path).iter().any(|atom| {
                matches!(atom, Cond::Unknown { text } if HOST_HEADER_RE.captures(text).is_some_and(|c| &c[1] == var))
            })
        {
            // The directory a search of the host found the header under.
            value = Value::HostDir {
                text: stmt.value.text.clone(),
            };
        }
        if matches!(value, Value::UnknownValue { .. })
            && let Some(cases) = self.value_cases(&stmt.value)
        {
            // One assignment per case, each under the path and the case's condition; the
            // variable is conditionally assigned from here on.
            let text = format!("{}={}", stmt.name, stmt.value.text);
            for (cond, literal) in cases {
                let cond = conj([path.clone(), cond]);
                let entry = Assignment {
                    cond: cond.clone(),
                    value: Value::Lit { text: literal.clone() },
                    text: text.clone(),
                };
                if !self.analysis.assigns.contains_key(&stmt.name) {
                    self.analysis.assigns.insert(stmt.name.clone(), Vec::new());
                    self.analysis.order.push(stmt.name.clone());
                }
                self.analysis
                    .assigns
                    .get_mut(&stmt.name)
                    .expect("inserted above")
                    .push(entry);
                if !self.pinned.contains(&stmt.name) {
                    self.state.insert(stmt.name.clone(), None);
                    self.branch_state
                        .insert(stmt.name.clone(), (cond, Value::Lit { text: literal }));
                }
            }
            return;
        }
        let entry = Assignment {
            cond: path.clone(),
            value: value.clone(),
            text: format!("{}={}", stmt.name, stmt.value.text),
        };
        if !self.analysis.assigns.contains_key(&stmt.name) {
            self.analysis.assigns.insert(stmt.name.clone(), Vec::new());
            self.analysis.order.push(stmt.name.clone());
        }
        self.analysis
            .assigns
            .get_mut(&stmt.name)
            .expect("inserted above")
            .push(entry);
        if self.pinned.contains(&stmt.name) {
            return;
        }
        if *path == Cond::TRUE {
            self.state.insert(stmt.name.clone(), Some(value));
        } else {
            // Conditionally assigned: the current value is no longer a single
            // symbol.  A later `test "$x" = ...` consults the decision list
            // (`decided`) instead of guessing.
            self.state.insert(stmt.name.clone(), None);
            self.branch_state.insert(stmt.name.clone(), (path.clone(), value));
        }
    }

    /// `if` / `elif` / `else`: a branch's condition is its test and no earlier branch taken.
    pub fn if_statement(&mut self, stmt: &sh::If, path: &Cond) {
        let indirect = !stmt.branches.iter().flat_map(|(expr, _)| expr).all(option_test);
        self.indirect += usize::from(indirect);
        let mut taken_before = Cond::FALSE;
        for (expr, body) in &stmt.branches {
            let cond = match expr {
                None => neg(taken_before.clone()),
                Some(expr) => {
                    let this = self.expr(expr);
                    let cond = conj([neg(taken_before.clone()), this.clone()]);
                    taken_before = disj([taken_before, this]);
                    cond
                }
            };
            self.seq(body, &conj([path.clone(), cond]));
        }
        self.indirect -= usize::from(indirect);
    }

    /// `case` arms in order: an arm's condition is its patterns matching the subject and no
    /// earlier arm having matched (first match wins).
    pub fn case_statement(&mut self, stmt: &sh::Case, path: &Cond) {
        let subject_var = stmt.subject.single_var();
        let subject_literal = stmt.subject.literal();
        let indirect = !option_word(&stmt.subject);
        self.indirect += usize::from(indirect);
        let mut taken_before = Cond::FALSE;
        for (patterns, body) in &stmt.items {
            let this = if let Some(literal) = &subject_literal {
                constant(patterns.iter().any(|p| fnmatchcase(literal, p)))
            } else if let Some(var) = &subject_var {
                self.match_(var, patterns)
            } else {
                // Each arm its own unknown: whether `*/no/*` matches `/$a/$b/` is one question
                // per arm, so the default arm is not the complement of the first.
                Cond::unknown(&format!("case {} in {}", stmt.subject.text, patterns.join("|")))
            };
            let cond = conj([neg(taken_before.clone()), this.clone()]);
            taken_before = disj([taken_before, this]);
            self.seq(body, &conj([path.clone(), cond]));
        }
        self.indirect -= usize::from(indirect);
    }

    // expressions

    /// A shell condition as a Cond: `test` comparisons and unary tests through `test_eq` /
    /// `nonempty`, `!`, `&&` and `||`, a macro placeholder as its guard, a flag command as a Flag
    /// atom, the cache-hit idioms as constants; anything else is Unknown.
    pub fn expr(&mut self, expr: &sh::Expr) -> Cond {
        match expr {
            sh::Expr::Not(not) => neg(self.expr(&not.expr)),
            sh::Expr::And(and) => {
                let conds: Vec<Cond> = and.exprs.iter().map(|e| self.expr(e)).collect();
                conj(conds)
            }
            sh::Expr::Or(or) => {
                let conds: Vec<Cond> = or.exprs.iter().map(|e| self.expr(e)).collect();
                disj(conds)
            }
            sh::Expr::TestEq(test) => {
                let cond = self.test_eq(&test.lhs, &test.rhs);
                if test.negate { neg(cond) } else { cond }
            }
            sh::Expr::TestUnary(test) => {
                let var = test.arg.single_var();
                let op = test.op.as_str();
                if (op == "-n" || op == "-z")
                    && let Some(var) = var
                {
                    let cond = self.nonempty(var);
                    return if op == "-z" { neg(cond) } else { cond };
                }
                if (op == "-n" || op == "-z") && CACHE_HIT_RE.is_match(test.arg.text.trim()) {
                    return constant(op == "-z"); // `test ${var+y}`: no cache to hit
                }
                Cond::unknown(&format!("test {} {}", test.op, test.arg.text))
            }
            sh::Expr::CmdExpr(cmd) => {
                if let Some(placeholder) = cmd.placeholder {
                    self.analysis.guards.entry(placeholder).or_insert(Cond::TRUE);
                    return Cond::unknown(&format!("status of macro call {placeholder}"));
                }
                let text = cmd.text.trim();
                if let Some(flag) = FLAG_COMMAND_RE.captures(text) {
                    return Cond::flag(&flag[1]);
                }
                if CACHE_HIT_RE.is_match(text) || CACHE_HIT_CMD_RE.is_match(text) {
                    return Cond::FALSE;
                }
                if let Some(command_var) = sh::simple_var(text) {
                    // `if $GL_GENERATE_FOO_H; then`: gnulib keeps `true` / `false` in GL_GENERATE_*
                    // and runs it.
                    return self.compare(command_var, "true");
                }
                if text == ":" || text == "true" {
                    return Cond::TRUE;
                }
                if text == "false" {
                    return Cond::FALSE;
                }
                Cond::unknown(text.split('\n').next().unwrap_or(""))
            }
            sh::Expr::UnknownExpr(unknown) => Cond::unknown(&unknown.text),
        }
    }

    /// `test A = B` (and `!=`, `-eq`, `-ne`): the cache-hit idiom, `test "$A:$B" = x:y` as a
    /// conjunction, swapped operands, the `test "x$var" = xyes` prefix idiom, then `compare` on the
    /// variable; two literals fold to a constant.
    pub fn test_eq(&self, lhs: &sh::Word, rhs: &sh::Word) -> Cond {
        let mut rhs = rhs;
        if CACHE_HIT_RE.is_match(lhs.text.trim()) && rhs.literal().as_deref() == Some("set") {
            return Cond::FALSE; // the cache variable is never pre-set
        }
        // `test "$A:$B" = false:0`: a conjunction of comparisons.
        if lhs.vars.len() > 1
            && let Some(literal) = rhs.literal()
            && literal.contains(':')
        {
            let parts: Vec<&str> = literal.split(':').collect();
            if parts.len() == lhs.vars.len() && lhs.text.matches('$').count() == lhs.vars.len() {
                return conj(lhs.vars.iter().zip(parts).map(|(var, part)| self.compare(var, part)));
            }
        }
        let mut var = lhs.single_var();
        if var.is_none()
            && let Some(rhs_var) = rhs.single_var()
            && lhs.literal().is_some()
        {
            var = Some(rhs_var); // `test yes = "$x"`
            rhs = lhs;
        }
        if var.is_none()
            && let Some(rhs_literal) = rhs.literal()
        {
            // `test "x$var" = xyes`: a literal prefix guards against empty values.
            if let Some(prefixed) = PREFIXED_VAR_RE.captures(&lhs.text)
                && lhs.vars.len() == 1
                && rhs_literal.starts_with(&prefixed[1])
            {
                return self.compare(&prefixed[2], &rhs_literal[prefixed[1].len()..]);
            }
        }
        let Some(var) = var else {
            if let (Some(lhs_literal), Some(rhs_literal)) = (lhs.literal(), rhs.literal()) {
                return constant(lhs_literal == rhs_literal);
            }
            return Cond::unknown(&format!("test {} = {}", lhs.text, rhs.text));
        };
        let Some(rhs_literal) = rhs.literal() else {
            if let Some(other) = rhs.single_var() {
                return Cond::unknown(&format!("test ${var} = ${other}"));
            }
            // `test "x$var" = xyes` style: strip a common literal prefix.
            return Cond::unknown(&format!("test ${var} = {}", rhs.text));
        };
        self.compare(var, &rhs_literal)
    }

    /// `$var = text` (`literal` is the text of the `Lit` compared with): the platform variables
    /// become platform atoms; a known literal folds to a constant; a probe or another module's
    /// variable becomes Truthy / Eq (an option's value a FlagValue); a conditionally assigned
    /// variable goes through `decided`.
    pub fn compare(&self, var: &str, literal: &str) -> Cond {
        let text = literal;
        if let Some(platform) = platform_condition(var, &[text.to_string()]) {
            return platform;
        }
        let Some(value) = self.lookup(var) else {
            if self.by_value.contains(var) {
                return Cond::eq_by_value(var, text);
            }
            if let Some(decided) = self.decided(var, &|v| self.value_compare(var, v, text)) {
                return decided;
            }
            return Cond::unknown(&format!("test ${var} = {text}"));
        };
        match self.value_compare(var, &value, text) {
            None => Cond::unknown(&format!("test ${var} = {text}")),
            Some(Verdict::Bool(verdict)) => constant(verdict),
            Some(Verdict::Cond(verdict)) => verdict,
        }
    }

    /// `$var = text` for one value the variable may hold: a literal folds to True / False; an
    /// option's value is a FlagValue; a probe or another module's variable is its success (Truthy)
    /// or its value (Eq); None when the value is not known.  The same resolution for a variable
    /// holding the value directly and for one it was copied into (nasm's PA_FIND_FUNC:
    /// `pa_find_func_found="$pa_cv_func___builtin_clz"`, then `test x"$pa_find_func_found" != xyes`).
    pub fn value_compare(&self, var: &str, value: &Value, text: &str) -> Option<Verdict> {
        if let Value::Lit { text: literal } = value {
            return Some(Verdict::Bool(literal == text));
        }
        if let Value::HostDir { .. } = value {
            return host_dir_equals(text);
        }
        let symbol = match value {
            Value::Probe { name } | Value::Ref { name } => Some(name.as_str()),
            _ => None,
        };
        if self.by_value.contains(var) || symbol.is_some_and(|name| self.by_value.contains(name)) {
            return Some(Verdict::Cond(Cond::eq_by_value(symbol.unwrap_or(var), text)));
        }
        if let Value::Ref { name } = value
            && name.starts_with(OPTVAL_PREFIX)
        {
            return Some(Verdict::Cond(option_value(name, text)));
        }
        if let Value::Ref { name } = value
            && (self.value_words.contains(name) || ALLCAPS_RE.is_match(name))
        {
            // Another module's ALLCAPS variable holds words (gnulib's `test $HAVE_LIBGMP
            // != yes`, the port substituting "no"): compared by value, not as a probe's success.
            return Some(Verdict::Cond(Cond::eq_by_value(name, text)));
        }
        if let Some(name) = symbol {
            if YES.contains(&text) {
                return Some(Verdict::Cond(Cond::truthy(name)));
            }
            if NO.contains(&text) {
                return Some(Verdict::Cond(neg(Cond::truthy(name))));
            }
            return Some(Verdict::Cond(Cond::eq(name, text)));
        }
        None
    }

    /// The condition under which a conditionally assigned variable's final value satisfies
    /// `predicate` (last assignment wins).
    ///
    /// Only when every assignment has a literal value and the assignments together cover every
    /// path; otherwise None (the value before the first assignment is not known here), unless
    /// nothing bound the variable before the body ran and `unset_empty` says so: then the paths no
    /// assignment covers hold the empty value (`excuse="disabled"` under one option, then
    /// `test x"$excuse" = x`).  Only for assignments under known conditions: with an opaque one in
    /// the list, the paths it leaves are as opaque as before.
    pub fn decided(&self, var: &str, predicate: &dyn Fn(&Value) -> Option<Verdict>) -> Option<Cond> {
        // The macros the body expanded in place assigned it too (translate's `settle` records
        // them in `inherited`, under the calls' conditions), after the body's own assignments: a
        // call follows the initialization it overrides (gmp's `want_cxx=no`, then
        // GMP_PROG_CXX_WORKS's `want_cxx=yes` under --enable-cxx; AM_CONDITIONAL(WANT_CXX) reads
        // both).
        let mut decisions: Vec<Assignment> = self.analysis.decisions(var).to_vec();
        decisions.extend(self.analysis.inherited.get(var).cloned().unwrap_or_default());
        if decisions.is_empty() {
            return None;
        }
        if let Some(unset_empty) = &self.unset_empty
            && !self.bound.contains(var)
            && unset_empty(var)
            && !decisions.iter().any(|d| has_unknown(&d.cond))
        {
            decisions.insert(
                0,
                Assignment {
                    cond: Cond::TRUE,
                    value: Value::lit(""),
                    text: format!("{var} unset"),
                },
            );
        }
        let mut verdicts: Vec<Verdict> = Vec::new();
        for d in &decisions {
            verdicts.push(predicate(&d.value)?);
        }
        // Paths that stop configure count as covered: the ones over the atoms the assignments
        // already mention (the if/elif chain's own `else as_fn_error`), so the tautology check
        // stays small; an unrelated error path (or one over an unknown) adds nothing.
        let mut own: Vec<Cond> = Vec::new();
        for d in &decisions {
            atoms_of(&d.cond, &mut own);
        }
        let fatal = self
            .fatal_paths
            .iter()
            .filter(|path| !has_unknown(path) && atoms(path).iter().all(|a| own.contains(a)))
            .cloned();
        let covered = disj(decisions.iter().map(|d| d.cond.clone()).chain(fatal));
        // Every path, or every path that reaches the statement being evaluated: a variable a
        // branch sets and then tests (BIND's `have_ecdsa`, all inside the `--with-openssl` arm)
        // is decided there, whatever the paths around the branch leave it.
        // An assignment in a branch around the statement covers it too, whatever opaque tests the
        // branch sits under (the script's search for OpenSSL's directory): its condition is part
        // of the path's.
        let here = conjuncts(&self.path);
        let around = decisions
            .iter()
            .any(|d| d.cond != Cond::TRUE && conjuncts(&d.cond).iter().all(|part| here.contains(part)));
        if !tautology(&covered) && !around && !tautology(&disj([neg(self.path.clone()), covered])) {
            return None;
        }
        let mut result = Cond::FALSE;
        for (index, decision) in decisions.iter().enumerate() {
            let later = disj(decisions[index + 1..].iter().map(|d| d.cond.clone()));
            let holds = conj([decision.cond.clone(), neg(later)]);
            match &verdicts[index] {
                Verdict::Bool(true) => result = disj([result, holds]),
                Verdict::Bool(false) => {}
                // a condition: the value is an option's (`gl_x=$enableval`)
                Verdict::Cond(verdict) => result = disj([result, conj([holds, verdict.clone()])]),
            }
        }
        Some(result)
    }

    /// `test -n $var` / `test -z $var` (and a bare word used as a condition): the same resolution
    /// as `compare`, for emptiness.
    pub fn nonempty(&self, var: &str) -> Cond {
        if (HOST_VARS.contains(&var) || GNUC_VARS.contains(&var)) && !self.state.contains_key(var) {
            return if HOST_VARS.contains(&var) {
                Cond::TRUE
            } else {
                Cond::Gnuc
            };
        }
        let value = self.lookup(var);
        match &value {
            Some(Value::Lit { text }) => return constant(!text.is_empty()),
            Some(Value::HostDir { .. }) => return Cond::TRUE,
            Some(Value::Ref { name }) if name.starts_with(OPTVAL_PREFIX) => {
                return Cond::TRUE; // an option's value is never empty once given
            }
            Some(Value::Probe { name }) | Some(Value::Ref { name }) => return Cond::truthy(name),
            None => {
                let decided = self.decided(var, &|v| match v {
                    Value::Lit { text } => Some(Verdict::Bool(!text.is_empty())),
                    v if is_option_value(Some(v)) => Some(Verdict::Cond(Cond::TRUE)),
                    Value::Probe { name } | Value::Ref { name } => Some(Verdict::Cond(Cond::truthy(name))),
                    Value::HostDir { .. } => Some(Verdict::Bool(true)),
                    Value::UnknownValue { .. } => None,
                });
                if let Some(decided) = decided {
                    return decided;
                }
            }
            Some(Value::UnknownValue { .. }) => {}
        }
        Cond::unknown(&format!("test -n ${var}"))
    }

    /// `case $var in patterns)`: the platform variables become platform atoms; a known literal
    /// folds to a constant; an option's value compares each pattern; a probe or another module's
    /// variable becomes Truthy / Eq / Glob; a conditionally assigned variable goes through
    /// `decided`.  (Python's `match`.)
    pub fn match_(&self, var: &str, patterns: &[String]) -> Cond {
        if patterns.iter().any(|p| p == "*") {
            return Cond::TRUE;
        }
        if let Some(platform) = platform_condition(var, patterns) {
            return platform;
        }
        let value = self.lookup(var);
        if let Some(Value::Lit { text }) = &value {
            return constant(patterns.iter().any(|p| fnmatchcase(text, p)));
        }
        if let Some(Value::HostDir { .. }) = &value
            && host_dir_matches(patterns).is_some()
        {
            return Cond::FALSE;
        }
        if is_option_value(value.as_ref()) {
            let value = value.as_ref().expect("an option value");
            return match option_match(value, patterns) {
                Some(matched) => matched,
                None => Cond::unknown(&format!("case ${var} in {}", patterns.join("|"))),
            };
        }
        if value.is_none()
            && let Some(decided) = self.decided(var, &|v| match v {
                Value::Lit { text } => Some(Verdict::Bool(patterns.iter().any(|p| fnmatchcase(text, p)))),
                v if is_option_value(Some(v)) => option_match(v, patterns).map(Verdict::Cond),
                Value::Probe { name } | Value::Ref { name } => Some(Verdict::Cond(symbol_match(name, patterns))),
                Value::HostDir { .. } => host_dir_matches(patterns),
                Value::UnknownValue { .. } => None,
            })
        {
            return decided;
        }
        if let Some(Value::Probe { name }) | Some(Value::Ref { name }) = &value {
            return symbol_match(name, patterns);
        }
        Cond::unknown(&format!("case ${var} in {}", patterns.join("|")))
    }

    // values

    /// The variable's current value: its binding, the value a branch on the current path assigned,
    /// or a `Ref` when this body never bound it; None when it was assigned conditionally off the
    /// current path (the decision list decides).
    pub fn lookup(&self, var: &str) -> Option<Value> {
        if let Some(value) = self.state.get(var) {
            if value.is_none() {
                // `enableval=yes` a few lines up in the same branch: the
                // value assigned under a path that implies the current one.
                if let Some((cond, branch_value)) = self.branch_state.get(var)
                    && self.on_path(cond)
                {
                    return Some(branch_value.clone());
                }
            }
            return value.clone();
        }
        // A variable only an inlined macro assigned so far, conditionally (settled into
        // `branch_state` without a binding): known on the paths that assignment covers.
        if let Some((cond, branch_value)) = self.branch_state.get(var)
            && self.on_path(cond)
        {
            return Some(branch_value.clone());
        }
        Some(Value::reference(var))
    }

    /// Whether `cond` holds wherever the current path does: the very same path (two statements of
    /// one branch, whatever opaque conditions the path carries) or one it implies.
    fn on_path(&self, cond: &Cond) -> bool {
        // `--disable-x` counts as an invocation: a path under it is a path, not nowhere.
        *cond == self.path || tautology_with_disabled(&disj([neg(self.path.clone()), cond.clone()]))
    }

    /// The literals of a word over one conditionally assigned variable, each with the condition
    /// it holds under: BIND's `BIND9_CO_RULE=".c.$O:"` after `O=lo` under `--with-libtool` and
    /// `O=o` otherwise is `.c.lo:` and `.c.o:` under the same two conditions.  Only when that
    /// variable's assignments are all literals and together cover every path (the last one
    /// wins where two overlap) and every other variable of the word holds a literal; None
    /// otherwise.
    fn value_cases(&self, word: &sh::Word) -> Option<Vec<(Cond, String)>> {
        if word.unknown || word.single_var().is_some() || word.vars.is_empty() {
            return None;
        }
        let mut pieces: IndexMap<String, String> = IndexMap::new();
        let mut varying: Option<&String> = None;
        for name in &word.vars {
            match self.lookup(name) {
                Some(Value::Lit { text }) => {
                    pieces.insert(name.clone(), text);
                }
                None if varying.is_none_or(|seen| seen == name) => varying = Some(name),
                _ => return None,
            }
        }
        let varying = varying?;
        if self
            .analysis
            .inherited
            .get(varying)
            .is_some_and(|more| !more.is_empty())
        {
            return None;
        }
        let decisions = self.analysis.decisions(varying);
        let literals: Vec<&String> = decisions
            .iter()
            .map(|d| match &d.value {
                Value::Lit { text } => Some(text),
                _ => None,
            })
            .collect::<Option<_>>()?;
        if decisions.iter().any(|d| has_unknown(&d.cond)) || !tautology(&disj(decisions.iter().map(|d| d.cond.clone())))
        {
            return None;
        }
        let mut cases: Vec<(Cond, String)> = Vec::new();
        for (index, literal) in literals.into_iter().enumerate() {
            // The last assignment wins: this one holds where no later one does.
            let later = disj(decisions[index + 1..].iter().map(|d| d.cond.clone()));
            let cond = conj([decisions[index].cond.clone(), neg(later)]);
            if cond == Cond::FALSE {
                continue;
            }
            let spelled = WORD_VAR_RE.replace_all(&word.text, |m: &Captures| {
                let name = m.get(1).or_else(|| m.get(2)).map(|g| g.as_str()).unwrap_or("");
                if name == varying {
                    literal.clone()
                } else {
                    pieces.get(name).cloned().unwrap_or_else(|| m[0].to_string())
                }
            });
            cases.push((cond, sh::unquote_word(&spelled)));
        }
        if cases.is_empty() { None } else { Some(cases) }
    }

    /// The symbolic value of a word: a literal, a variable's current value, or a word whose every
    /// variable holds a known literal spelled out; anything else is an UnknownValue.
    pub fn value(&self, word: &sh::Word) -> Value {
        if word.unknown {
            return Value::unknown(&word.text);
        }
        if let Some(literal) = word.literal() {
            return Value::Lit { text: literal };
        }
        if let Some(var) = word.single_var() {
            return self.lookup(var).unwrap_or_else(|| Value::unknown(&word.text));
        }
        // `FUSE_CFLAGS="$FUSE_CFLAGS -DFUSE_USE_VERSION=32"` after `FUSE_CFLAGS=""`: a word whose
        // every variable holds a known literal is that literal spelled out.
        let mut pieces: IndexMap<String, String> = IndexMap::new();
        for name in &word.vars {
            match self.lookup(name) {
                Some(Value::Lit { text }) => {
                    pieces.insert(name.clone(), text);
                }
                _ => return Value::unknown(&word.text),
            }
        }
        let text = WORD_VAR_RE.replace_all(&word.text, |m: &Captures| {
            let name = m.get(1).or_else(|| m.get(2)).map(|g| g.as_str()).unwrap_or("");
            pieces.get(name).cloned().unwrap_or_else(|| m[0].to_string())
        });
        Value::Lit {
            text: sh::unquote_word(&text),
        }
    }
}

#[cfg(test)]
mod tests {
    /// The parsed shell of a test, which the grammar always accepts.
    fn parse_sh(text: &str) -> sh::Seq {
        sh::parse(text).expect("the test shell parses")
    }

    use super::*;

    /// `textwrap.dedent`: the common leading whitespace of the non-blank lines removed, blank lines
    /// emptied.
    fn dedent(text: &str) -> String {
        let lines: Vec<&str> = text.split('\n').collect();
        let indent = lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.len() - line.trim_start().len())
            .min()
            .unwrap_or(0);
        lines
            .iter()
            .map(|line| if line.trim().is_empty() { "" } else { &line[indent..] })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn bindings(pairs: &[(&str, Value)]) -> IndexMap<String, Value> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect()
    }

    fn analyze(text: &str, bindings: IndexMap<String, Value>) -> Analysis {
        Evaluator::new(bindings).run(&parse_sh(&dedent(text)))
    }

    /// The decisions of `name`, `(cond, value)` per assignment.
    fn pairs(analysis: &Analysis, name: &str) -> Vec<(Cond, Value)> {
        analysis
            .decisions(name)
            .iter()
            .map(|d| (d.cond.clone(), d.value.clone()))
            .collect()
    }

    fn only<T: Clone>(items: &[T]) -> T {
        assert_eq!(items.len(), 1, "expected exactly one item");
        items[0].clone()
    }

    // Dataflow

    #[test]
    fn test_word_over_a_conditionally_assigned_literal() {
        // BIND: `O=lo` under --with-libtool and `O=o` otherwise, then `BIND9_CO_RULE=".c.$O:"`.
        let analysis = analyze(
            "\
        case $use_libtool in
          yes) O=lo ;;
          *) O=o ;;
        esac
        RULE=\".c.$O:\"
        OTHER=\"$O.$unknown\"
        ",
            IndexMap::new(),
        );
        let o = pairs(&analysis, "O");
        let rule = pairs(&analysis, "RULE");
        assert_eq!(
            rule,
            vec![
                (o[0].0.clone(), Value::lit(".c.lo:")),
                (o[1].0.clone(), Value::lit(".c.o:")),
            ]
        );
        // A second variable that is not a literal keeps the word unknown.
        assert!(matches!(only(&pairs(&analysis, "OTHER")).1, Value::UnknownValue { .. }));
    }

    #[test]
    fn test_directory_a_header_search_found_is_no_option_word() {
        // BIND's `--with-openssl`: `use_openssl=$d` where `$d/include/openssl/opensslv.h` exists.
        // The directory is some path of the host: never empty, never `no` or `yes`; whether it
        // is one particular path is not known.
        let analysis = analyze(
            "\
        if test -f \"$d/include/openssl/opensslv.h\"; then
          use_openssl=$d
        fi
        other=$d
        ",
            IndexMap::new(),
        );
        let found = only(&pairs(&analysis, "use_openssl")).1;
        assert!(matches!(found, Value::HostDir { .. }), "{found:?}");
        assert!(!matches!(only(&pairs(&analysis, "other")).1, Value::HostDir { .. }));
        assert!(matches!(host_dir_equals("no"), Some(Verdict::Bool(false))));
        assert!(host_dir_equals("/usr").is_none());
        let words = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert!(matches!(
            host_dir_matches(&words(&["no", "auto"])),
            Some(Verdict::Bool(false))
        ));
        assert!(host_dir_matches(&words(&["no", "*"])).is_none());
        assert!(host_dir_matches(&words(&["/usr"])).is_none());
    }

    #[test]
    fn test_variable_decided_inside_the_branch_that_tests_it() {
        // BIND: `have_ecdsa` is assigned and tested inside the OpenSSL arm only.  The paths
        // around the arm leave it unset, which says nothing about the test inside.
        let text = "\
        case $use_openssl in
          no) : ;;
          *)
            have_ecdsa=yes
            case $with_ecdsa in
              no) have_ecdsa=no ;;
            esac
            case $have_ecdsa in
              yes) __RCCAC_NODE_1__ ;;
            esac
            ;;
        esac
        __RCCAC_NODE_2__
        ";
        let analysis = analyze(text, IndexMap::new());
        let guard = &analysis.guards[&1];
        assert!(!has_unknown(guard), "{guard}");
        assert_eq!(analysis.guards[&2], Cond::TRUE);
        // Under a test the analysis cannot read: the branch is still the same branch.
        let opaque = text.replace("case $use_openssl in", "case `uname`$use_openssl in");
        let analysis = analyze(&opaque, IndexMap::new());
        let guard = format!("{}", analysis.guards[&1]);
        assert!(!guard.contains("have_ecdsa"), "{guard}");
    }

    #[test]
    fn test_case_on_composite_subject_stays_unknown() {
        // make's jobserver: `case /$a/$b/ in */no/*)`: neither arm is decidable, and the default
        // arm is not the complement of the first (an Unknown is not a proposition).
        let analysis = analyze(
            "\
        case /$make_cv_job_server/$user_job_server/ in
          */no/*) : ;;
          *) __RCCAC_NODE_7__ ;;
        esac
        ",
            IndexMap::new(),
        );
        let guard = &analysis.guards[&7];
        assert_ne!(*guard, Cond::FALSE);
        assert!(has_unknown(guard));
        assert_eq!(
            *guard,
            Cond::And {
                conds: vec![
                    neg(Cond::unknown("case /$make_cv_job_server/$user_job_server/ in */no/*")),
                    Cond::unknown("case /$make_cv_job_server/$user_job_server/ in *"),
                ]
            }
        );
        let unknown = Cond::unknown("x");
        assert_eq!(
            conj([unknown.clone(), neg(unknown.clone())]),
            Cond::And {
                conds: vec![
                    unknown.clone(),
                    Cond::Not {
                        cond: Box::new(unknown.clone())
                    }
                ]
            }
        );
        assert_eq!(
            disj([unknown.clone(), neg(unknown.clone())]),
            Cond::Or {
                conds: vec![
                    unknown.clone(),
                    Cond::Not {
                        cond: Box::new(unknown.clone())
                    }
                ]
            }
        );
    }

    #[test]
    fn test_strerror_0() {
        let analysis = analyze(
            "\
        REPLACE_STRERROR_0=0
        __RCCAC_NODE_1__
        case \"$gl_cv_func_strerror_0_works\" in
          *yes) ;;
          *)
            REPLACE_STRERROR_0=1
            __RCCAC_NODE_2__
            ;;
        esac
        ",
            bindings(&[(
                "gl_cv_func_strerror_0_works",
                Value::probe("gl_cv_func_strerror_0_works"),
            )]),
        );
        assert_eq!(analysis.guards[&1], Cond::TRUE);
        assert_eq!(analysis.guards[&2], neg(Cond::truthy("gl_cv_func_strerror_0_works")));
        assert_eq!(
            pairs(&analysis, "REPLACE_STRERROR_0"),
            vec![
                (Cond::TRUE, Value::lit("0")),
                (neg(Cond::truthy("gl_cv_func_strerror_0_works")), Value::lit("1")),
            ]
        );
        // NOTE(port): `lower.requires_list(analysis.guards[2]) == ["!gl_cv_func_strerror_0_works"]`
        // is lower's assertion.
    }

    #[test]
    fn test_fstat_host_os_and_external_variable() {
        let analysis = analyze(
            "\
        case \"$host_os\" in
          darwin* | mingw* | windows* | solaris*)
            REPLACE_FSTAT=1
            ;;
        esac
        __RCCAC_NODE_3__
        if test $HAVE_FCHDIR = 0; then
          case \"$gl_cv_func_open_directory_works\" in
            *yes) ;;
            *)
              REPLACE_FSTAT=1
              ;;
          esac
        fi
        ",
            IndexMap::new(),
        );
        let decisions = analysis.decisions("REPLACE_FSTAT");
        assert_eq!(decisions.len(), 2);
        let (first, second) = (&decisions[0], &decisions[1]);
        assert_eq!(
            first.cond,
            Cond::host_os(&["darwin*", "mingw*", "windows*", "solaris*"])
        );
        assert_eq!(
            second.cond,
            Cond::And {
                conds: vec![
                    Cond::eq_by_value("HAVE_FCHDIR", "0"), // another module's ALLCAPS variable: its words
                    neg(Cond::truthy("gl_cv_func_open_directory_works")),
                ]
            }
        );
        // NOTE(port): the `lower.os_arms` / `unmatched_patterns` / `expression` assertions are
        // lower's.
    }

    #[test]
    fn test_posix_memalign_if_else_and_globs() {
        let analysis = analyze(
            "\
        if test $ac_cv_func_posix_memalign = yes; then
          __RCCAC_NODE_5__
          case \"$gl_cv_func_posix_memalign_works\" in
            *yes) ;;
            *) REPLACE_POSIX_MEMALIGN=1 ;;
          esac
        else
          HAVE_POSIX_MEMALIGN=0
          case \"$gl_cv_onwards_func_posix_memalign\" in
            future*) REPLACE_POSIX_MEMALIGN=1 ;;
          esac
        fi
        ",
            bindings(&[
                ("ac_cv_func_posix_memalign", Value::probe("ac_cv_func_posix_memalign")),
                (
                    "gl_cv_func_posix_memalign_works",
                    Value::probe("gl_cv_func_posix_memalign_works"),
                ),
            ]),
        );
        assert_eq!(analysis.guards[&5], Cond::truthy("ac_cv_func_posix_memalign"));
        let have = only(analysis.decisions("HAVE_POSIX_MEMALIGN"));
        assert_eq!(have.cond, neg(Cond::truthy("ac_cv_func_posix_memalign")));
        let replace = analysis.decisions("REPLACE_POSIX_MEMALIGN");
        assert_eq!(replace.len(), 2);
        // NOTE(port): the Python asserts through `lower.expression`; the conditions it lowers are
        // asserted structurally here.
        assert_eq!(
            replace[0].cond,
            conj([
                Cond::truthy("ac_cv_func_posix_memalign"),
                neg(Cond::truthy("gl_cv_func_posix_memalign_works"))
            ])
        );
        // `future*` is a glob on an external variable: not expressible.
        assert_eq!(
            replace[1].cond,
            conj([
                neg(Cond::truthy("ac_cv_func_posix_memalign")),
                Cond::glob("gl_cv_onwards_func_posix_memalign", "future*"),
            ])
        );
    }

    #[test]
    fn test_colon_joined_compare_and_cross_guess() {
        let analysis = analyze(
            "\
        if test \"$GL_GENERATE_ERRNO_H:$REPLACE_STRERROR_0\" = false:0; then
          X=1
        fi
        case \"$host_os\" in
          *-gnu* | gnu*) gl_cv_w=\"guessing yes\" ;;
          mingw* | windows*) gl_cv_w=\"guessing yes\" ;;
          *) gl_cv_w=\"$gl_cross_guess_normal\" ;;
        esac
        ",
            IndexMap::new(),
        );
        let x = only(analysis.decisions("X"));
        assert_eq!(
            x.cond,
            conj([
                Cond::eq_by_value("GL_GENERATE_ERRNO_H", "false"),
                Cond::eq_by_value("REPLACE_STRERROR_0", "0")
            ])
        );
        let guesses = analysis.decisions("gl_cv_w");
        // NOTE(port): `lower.guess_value` reads "yes" / "yes" / "no" from these literals.
        assert_eq!(
            guesses.iter().map(|g| g.value.clone()).collect::<Vec<_>>(),
            vec![
                Value::lit("guessing yes"),
                Value::lit("guessing yes"),
                Value::lit("guessing no")
            ]
        );
        let gnu = Cond::host_os(&["*-gnu*", "gnu*"]);
        let windows = Cond::host_os(&["mingw*", "windows*"]);
        assert_eq!(guesses[0].cond, gnu);
        assert_eq!(guesses[1].cond, conj([neg(gnu.clone()), windows.clone()]));
        assert_eq!(guesses[2].cond, neg(disj([gnu.clone(), windows.clone()])));
        assert_eq!(substitute_host_os(&guesses[2].cond, Some("linux-gnu")), Cond::FALSE);
        assert_eq!(substitute_host_os(&guesses[2].cond, Some("mingw32")), Cond::FALSE);
        assert_eq!(substitute_host_os(&guesses[2].cond, Some("solaris2.11")), Cond::TRUE);
    }

    #[test]
    fn test_prefixed_compare() {
        let analysis = analyze(
            "if test \"x$ac_cv_header_x_h\" = xyes; then\n  X=1\nfi\n",
            bindings(&[("ac_cv_header_x_h", Value::probe("ac_cv_header_x_h"))]),
        );
        let x = only(analysis.decisions("X"));
        assert_eq!(x.cond, Cond::truthy("ac_cv_header_x_h"));
    }

    #[test]
    fn test_aborts_under_option_tests_alone() {
        // gmp's `want_cxx` is set in a loop the walk does not follow: the abort under it is not
        // the options' to decide, whatever the analysis folds the test to.
        let analysis = analyze(
            r#"
            want_cxx=no
            if test "x$with_ssl" = xno && test "x$enable_tls" != xno; then
              as_fn_error $? "SSL not found" "$LINENO" 5
            fi
            if test "$enable_cxx" = yes; then
              if test $want_cxx = no; then
                as_fn_error $? "C++ compiler not available" "$LINENO" 5
              fi
            fi
            case $enable_fat in
              yes) as_fn_error $? "no fat" "$LINENO" 5 ;;
            esac
            case $host in
              *) as_fn_error $? "no host" "$LINENO" 5 ;;
            esac
            "#,
            IndexMap::new(),
        );
        let messages: Vec<&str> = analysis.aborts.iter().map(|(_, message)| message.as_str()).collect();
        assert_eq!(
            messages,
            vec!["SSL not found", "C++ compiler not available", "no fat", "no host"]
        );
        assert_eq!(analysis.option_aborts, IndexSet::from([0, 2]));
    }

    #[test]
    fn test_tautology_with_the_disabled_invocation() {
        // readline's `opt=yes`, `opt=$enableval` under the option, then `test $opt = yes`: true
        // when the option is not given or given as yes, false under `--disable-x`.
        let given = Cond::Flag {
            name: "paste".to_string(),
        };
        let yes = Cond::FlagValue {
            name: "paste".to_string(),
            value: "yes".to_string(),
        };
        let enabled = disj([neg(given.clone()), conj([given.clone(), yes])]);
        assert!(tautology(&enabled));
        assert!(!tautology_with_disabled(&enabled));
        assert_eq!(substitute_option(&enabled, "paste", Some("no")), Cond::FALSE);
        // Given or not given is every invocation.
        assert!(tautology(&Cond::Or {
            conds: vec![given.clone(), neg(given)]
        }));
    }

    #[test]
    fn test_package_libs_tests_follow_the_package() {
        // BIND's libxml2: `X_LIBS` from pkg-config, or from a script under a path the option
        // names; what the script does next sits under `test -n "$X_LIBS"`.
        let analysis = analyze(
            "        X_LIBS=
        case $with_x in
          no) ;;
          *) X_LIBS=`$with_x/bin/x-config --libs` ;;
        esac
        if test -n \"$X_LIBS\"; then
          __RCCAC_NODE_3__
        fi
        ",
            IndexMap::new(),
        );
        let guard = &analysis.guards[&3];
        assert!(has_unknown(guard));
        // No package of that name was found: the condition stays as it was.
        assert_eq!(&substitute_package_libs(guard, &|_| None), guard);
        let looked = Cond::flag_value("x", "yes");
        let found = substitute_package_libs(guard, &|variable| (variable == "X_LIBS").then(|| looked.clone()));
        assert_eq!(found, looked);
    }

    #[test]
    fn test_empty_option_pattern_is_the_option_not_given() {
        // BIND's `case "$enable_linux_caps" in yes|'')`: on unless disabled, and no third state.
        let analysis = analyze(
            "        if __RCCAC_FLAG_caps__; then
          enable_caps=$__rccac_optval_caps
        else
          enable_caps=
        fi
        case \"$enable_caps\" in
          yes|'')
            __RCCAC_NODE_3__
            ;;
          no) ;;
        esac
        ",
            IndexMap::new(),
        );
        let guard = &analysis.guards[&3];
        assert!(
            flag_atoms(guard)
                .iter()
                .all(|atom| !matches!(atom, Cond::FlagValue { value, .. } if value.is_empty()))
        );
        assert_eq!(substitute_option(guard, "caps", None), Cond::TRUE);
        assert_eq!(substitute_option(guard, "caps", Some("yes")), Cond::TRUE);
        assert_eq!(substitute_option(guard, "caps", Some("no")), Cond::FALSE);
    }

    #[test]
    fn test_abort_under_either_of_two_options() {
        // ppp: without OpenSSL, configure stops unless both EAP-TLS and PEAP are disabled.
        let analysis = analyze(
            "        if __RCCAC_FLAG_ssl__; then
          with_ssl=$__rccac_optval_ssl
        else
          with_ssl=
        fi
        if __RCCAC_FLAG_eaptls__; then
          enable_eaptls=$__rccac_optval_eaptls
        else
          enable_eaptls=
        fi
        if __RCCAC_FLAG_peap__; then
          enable_peap=$__rccac_optval_peap
        else
          enable_peap=
        fi
        if test \"x${with_ssl}\" != \"xno\"
        then :
          :
        else case e in #(
          e)
            if test \"x${enable_eaptls}\" != \"xno\" || test \"x${enable_peap}\" != \"xno\"
        then :
          as_fn_error $? \"SSL not found\" \"$LINENO\" 5
        fi
         ;;
        esac
        fi
        ",
            IndexMap::new(),
        );
        assert_eq!(analysis.option_aborts, IndexSet::from([0]));
        let path = &analysis.aborts[0].0;
        assert_eq!(
            option_names(path),
            vec!["ssl".to_string(), "eaptls".to_string(), "peap".to_string()]
        );
        let given = |cond: &Cond, ssl: Option<&str>, eaptls: Option<&str>, peap: Option<&str>| {
            let cond = substitute_option(cond, "ssl", ssl);
            let cond = substitute_option(&cond, "eaptls", eaptls);
            substitute_option(&cond, "peap", peap)
        };
        assert_eq!(given(path, Some("no"), None, None), Cond::TRUE);
        assert_eq!(given(path, Some("no"), Some("no"), None), Cond::TRUE);
        assert_eq!(given(path, Some("no"), Some("no"), Some("no")), Cond::FALSE);
        assert_eq!(given(path, None, None, None), Cond::FALSE);
    }

    #[test]
    fn test_host_header_searches_taken_as_found() {
        // BIND's `--with-zlib`: looked for under /usr and friends unless the option says no.
        let analysis = analyze(
            "        if __RCCAC_FLAG_zlib__; then
          with_zlib=$__rccac_optval_zlib
        else
          with_zlib=auto
        fi
        have_zlib=
        case $with_zlib in
          no) ;;
          auto|yes)
            for d in /usr /usr/local; do
              if test -f \"${d}/include/zlib.h\"; then
                have_zlib=yes
              fi
            done
            ;;
        esac
        if test \"X${have_zlib}\" != X; then
          __RCCAC_NODE_3__
        fi
        ",
            IndexMap::new(),
        );
        let guard = &analysis.guards[&3];
        assert_eq!(host_headers(guard), vec!["zlib.h".to_string()]);
        // A header nothing provides leaves the condition as it was.
        assert_eq!(&substitute_host_headers(guard, &|_| false), guard);
        let found = substitute_host_headers(guard, &|header| header == "zlib.h");
        assert_eq!(option_names(&found), vec!["zlib".to_string()]);
        assert!(!has_unknown(&found));
        assert_eq!(substitute_option(&found, "zlib", Some("no")), Cond::FALSE);
        assert_eq!(substitute_option(&found, "zlib", None), Cond::TRUE);
    }

    #[test]
    fn test_configure_option_through_enableval() {
        let analysis = analyze(
            "        if __RCCAC_FLAG_dfltcc__; then
          enableval=yes
          enable_dfltcc=yes
          case $enableval in
            yes|no) gl_dfltcc=$enableval ;;
            *) : # AC_MSG_ERROR ;;
          esac
        else
          enable_dfltcc=no
          gl_dfltcc=no
        fi
        if test \"$gl_dfltcc\" = yes; then
          __RCCAC_NODE_3__
        fi
        ",
            IndexMap::new(),
        );
        assert_eq!(analysis.guards[&3], Cond::flag("dfltcc"));
        // NOTE(port): `lower.flag_arms` gives `{":dfltcc_enabled": TRUE, DEFAULT_ARM: FALSE}`.
    }

    #[test]
    fn test_option_invocations_agreeing_on_a_condition_are_no_split() {
        // `test "$enable_lzma" != no` for an option off by default: `--enable-lzma` and the option
        // not given both differ from `no`, and the invocation that would not (`--disable-lzma`)
        // has no flag value, so the arms would agree; the condition is one default arm, its value
        // the invocations' common one, and no option label is registered.  Its negation (checks
        // only `--disable-lzma` runs) is the same with FALSE.
        let analysis = analyze(
            "\
        if __RCCAC_FLAG_lzma__; then
          enable_lzma=$__rccac_optval_lzma
        else
          enable_lzma=
        fi
        if test x\"$enable_lzma\" != xno; then
          __RCCAC_NODE_1__
        fi
        if test x\"$enable_lzma\" = xno; then
          __RCCAC_NODE_2__
        fi
        ",
            IndexMap::new(),
        );
        // NOTE(port): the Python asserts through `lower.flag_arms`; the conditions it lowers are
        // asserted structurally here, and over the invocations it enumerates.
        let given_no = conj([Cond::flag("lzma"), Cond::flag_value("lzma", "no")]);
        assert_eq!(analysis.guards[&1], neg(given_no.clone()));
        assert_eq!(analysis.guards[&2], given_no);
        for value in [None, Some("yes")] {
            assert_eq!(substitute_option(&analysis.guards[&1], "lzma", value), Cond::TRUE);
            assert_eq!(substitute_option(&analysis.guards[&2], "lzma", value), Cond::FALSE);
        }
    }

    #[test]
    fn test_option_values_and_platform_dimensions() {
        // `--with-ssl=openssl` is an option value; host CPU and `$GCC` are select dimensions.
        let analysis = analyze(
            "\
        if __RCCAC_FLAG_ssl__; then
          withval=$__rccac_optval_ssl
          with_ssl=$__rccac_optval_ssl
        else
          with_ssl=no
        fi
        if test \"$with_ssl\" = openssl; then
          __RCCAC_NODE_1__
        fi
        case $host_cpu in
          x86_64 | amd64) __RCCAC_NODE_2__ ;;
        esac
        if test \"$GCC\" = yes; then
          __RCCAC_NODE_3__
        fi
        case $host in
          x86_64-*-linux*) __RCCAC_NODE_4__ ;;
        esac
        ",
            IndexMap::new(),
        );
        assert!(flag_atoms(&analysis.guards[&1]).contains(&Cond::flag_value("ssl", "openssl")));
        assert_eq!(
            analysis.guards[&1],
            conj([Cond::flag("ssl"), Cond::flag_value("ssl", "openssl")])
        );
        assert_eq!(analysis.guards[&2], Cond::host_cpu(&["x86_64", "amd64"]));
        assert_eq!(analysis.guards[&3], Cond::Gnuc);
        assert_eq!(
            analysis.guards[&4],
            conj([Cond::host_cpu(&["x86_64"]), Cond::host_os(&["linux*"])])
        );
        // NOTE(port): the `lower.flag_arms` / `cpu_arms` / `compiler_arms` / `platform_atoms`
        // assertions are lower's; the substitutions they rest on:
        assert_eq!(substitute_host_cpu(&analysis.guards[&2], Some("x86_64")), Cond::TRUE);
        assert_eq!(substitute_host_cpu(&analysis.guards[&2], None), Cond::FALSE);
        assert_eq!(substitute_gnuc(&analysis.guards[&3], false), Cond::FALSE);
        assert_eq!(host_cpu_atoms(&analysis.guards[&4]).len(), 1);
        assert_eq!(host_os_atoms(&analysis.guards[&4]).len(), 1);
    }

    #[test]
    fn test_unknowns_are_reported_not_guessed() {
        let analysis = analyze(
            "\
        eval \"foo=\\$bar\"
        if some_command; then
          __RCCAC_NODE_9__
        fi
        ",
            IndexMap::new(),
        );
        assert_eq!(analysis.unknowns, vec!["eval \"foo=\\$bar\"".to_string()]);
        assert_eq!(analysis.guards[&9], Cond::unknown("some_command"));
        // NOTE(port): `lower.requires_list(analysis.guards[9]) is None` is lower's assertion.
    }

    #[test]
    fn test_backticks_pair_within_a_line() {
        // A GNU-style `word' in a comment must not pair with the next real
        // command substitution: SHLIB_MAJOR is a substitution, not `expr`.
        let text = dedent(
            "\
        # don't use `foo' here
        SHLIB_MAJOR=`expr \"$LIBVERSION\" : '\\([0-9]\\)\\..*'`
        ",
        );
        let analysis = Evaluator::default().run(&parse_sh(&text));
        let decision = only(analysis.decisions("SHLIB_MAJOR"));
        assert!(matches!(decision.value, Value::UnknownValue { .. }));
    }

    #[test]
    fn test_substitute_empty_and_mentions() {
        let analysis = Evaluator::default().run(&parse_sh("test -n \"$ARFLAGS\" || ARFLAGS=\"cr\"\n"));
        let decision = only(analysis.decisions("ARFLAGS"));
        assert_eq!(decision.cond, neg(Cond::truthy("ARFLAGS")));
        assert!(mentions(&decision.cond, "ARFLAGS"));
        assert!(!mentions(&decision.cond, "CFLAGS"));
        assert_eq!(substitute_empty(&decision.cond, "ARFLAGS"), Cond::TRUE);
        assert_eq!(substitute_empty(&Cond::eq("X", "yes"), "X"), Cond::FALSE);
        assert_eq!(substitute_empty(&Cond::eq("X", ""), "X"), Cond::TRUE);
        assert_eq!(substitute_empty(&Cond::truthy("Y"), "X"), Cond::truthy("Y"));
    }

    #[test]
    fn test_backticks_across_lines_but_not_in_comments() {
        let text = "# don't use `foo' here\nX=`cat <<EOF\nabc\nEOF`\nY=1\n";
        let analysis = Evaluator::default().run(&parse_sh(text));
        let x = only(analysis.decisions("X"));
        assert!(matches!(x.value, Value::UnknownValue { .. }));
        let y = only(analysis.decisions("Y"));
        assert_eq!(y.value, Value::lit("1"));
    }

    #[test]
    fn test_cache_hit_guards_never_hold() {
        // AC_CACHE_VAL's `if test ${var+y}` (and the older spellings) wrap the
        // commands; a fresh configure has no cache, so the commands always run.
        for guard in [
            "test ${gl_cv_x+y}",
            "${gl_cv_x+:} false",
            "test \"${gl_cv_x+set}\" = set",
        ] {
            let text = format!("if {guard}\nthen :\nelse\n  gl_cv_x=yes\nfi\n");
            let analysis = Evaluator::default().run(&parse_sh(&text));
            let decision = only(analysis.decisions("gl_cv_x"));
            assert_eq!(decision.cond, Cond::TRUE, "{guard}");
        }
    }

    // Inherited assignments

    #[test]
    fn test_decided_reads_inlined_macro_assignments() {
        // gmp's `want_cxx=no`, then GMP_PROG_CXX_WORKS (expanded in place) assigning
        // `want_cxx=yes` under --enable-cxx: `test $want_cxx = yes` is the macro's condition, not
        // "never".
        let mut analysis = analyze("want_cxx=no\n", IndexMap::new());
        assert!(analysis.evaluator.is_some());
        // translate's `settle`: the inlined macro's conditional assignment voids the literal
        analysis.inherited.insert(
            "want_cxx".to_string(),
            vec![Assignment {
                cond: Cond::truthy("enable_cxx"),
                value: Value::lit("yes"),
                text: "want_cxx=yes".to_string(),
            }],
        );
        let (yes, no) = analysis
            .with_evaluator(|evaluator| {
                evaluator.state.insert("want_cxx".to_string(), None);
                evaluator
                    .branch_state
                    .insert("want_cxx".to_string(), (Cond::truthy("enable_cxx"), Value::lit("yes")));
                (
                    evaluator.compare("want_cxx", "yes"),
                    evaluator.compare("want_cxx", "no"),
                )
            })
            .expect("the analysis of a run has its evaluator");
        assert_eq!(yes, Cond::truthy("enable_cxx"));
        assert_eq!(no, neg(Cond::truthy("enable_cxx")));
        // The records are back in the analysis afterwards.
        assert_eq!(analysis.decisions("want_cxx").len(), 1);
        assert!(analysis.inherited.contains_key("want_cxx"));
    }

    // gl_CONDITIONAL shapes: the shell gnulib-comp.m4 puts in gl_CONDITIONAL's second argument

    fn condition(shell: &str) -> Cond {
        let seq = parse_sh(&format!("if {shell}; then :; fi\n"));
        assert_eq!(seq.stmts.len(), 1);
        let sh::Stmt::If(stmt) = &seq.stmts[0] else {
            panic!("an if statement");
        };
        let (expr, _) = &stmt.branches[0];
        let expr = expr.as_ref().unwrap_or_else(|| panic!("{shell}"));
        Evaluator::default().expr(expr)
    }

    #[test]
    fn test_negated_brace_groups() {
        // tree-sitter-bash reads `! {` as a command named `{`; the translator
        // rewrites the groups as subshells before parsing (see _test_condition).
        let cond = condition(
            "! ( test $HAVE_ISWCNTRL = 0 || test $REPLACE_ISWCNTRL = 1; ) \
             && ( test $HAVE_ISWBLANK = 0 || test $REPLACE_ISWBLANK = 1; )",
        );
        // !(A || B) && (C || D).  NOTE(port): the Python asserts the lowered expression; the
        // condition it lowers is asserted here.
        assert_eq!(
            cond,
            conj([
                neg(disj([
                    Cond::eq_by_value("HAVE_ISWCNTRL", "0"),
                    Cond::eq_by_value("REPLACE_ISWCNTRL", "1")
                ])),
                disj([
                    Cond::eq_by_value("HAVE_ISWBLANK", "0"),
                    Cond::eq_by_value("REPLACE_ISWBLANK", "1")
                ]),
            ]),
            "{cond}"
        );
    }

    #[test]
    fn test_brace_group_alone() {
        let cond = condition("{ test $HAVE_X = 0 || test $REPLACE_X = 1; }");
        // NOTE(port): lowered as `HAVE_X==0 || REPLACE_X!=0` (REPLACE_*: zero or not).
        assert_eq!(
            cond,
            disj([Cond::eq_by_value("HAVE_X", "0"), Cond::eq_by_value("REPLACE_X", "1")])
        );
    }

    // Symbolic values: copies of a probe's result and the m4sh spellings of tests

    #[test]
    fn test_prefixed_test_with_quotes_after_the_prefix() {
        // nasm's PA macros: `test x"$var" != xno` (the quote after the x) is the same test as
        // `test "x$var"`.
        let analysis = analyze(
            "
        if test x\"$gl_cv_foo\" != xno; then
          X=1
        fi
    ",
            bindings(&[("gl_cv_foo", Value::probe("gl_cv_foo"))]),
        );
        let assignment = only(analysis.decisions("X"));
        assert_eq!(assignment.cond, Cond::truthy("gl_cv_foo"));
    }

    #[test]
    fn test_copy_of_a_probe_result_compares_as_the_probe() {
        // nasm's PA_FIND_FUNC: `found="$pa_cv_func_x"`, then `test x"$found" != xyes` is the
        // probe's failure, also when the copy is one of several conditional assignments
        // (`decided`).
        let analysis = analyze(
            "
        found=no
        if test \"$a\" = yes; then
          found=\"$pa_cv_func_x\"
        fi
        if test x\"$found\" != xyes; then
          X=1
        fi
    ",
            bindings(&[("a", Value::reference("a"))]),
        );
        let assignment = only(analysis.decisions("X"));
        assert_eq!(
            assignment.cond,
            neg(conj([Cond::truthy("a"), Cond::truthy("pa_cv_func_x")]))
        );
    }

    #[test]
    fn test_pinned_variable_keeps_its_binding() {
        // A compiler-option test's cache variable reads what the translator bound it to (no),
        // whatever the shell around the probe assigns (`pa_cv_CFLAGS__Wall=yes` before the probe
        // that may reset it).
        let evaluator = Evaluator::new(bindings(&[("pa_cv_CFLAGS__Wall", Value::lit("no"))]))
            .with_pinned(["pa_cv_CFLAGS__Wall".to_string()].into_iter().collect());
        let analysis = evaluator.run(&parse_sh(&dedent(
            "
        pa_cv_CFLAGS__Wall=yes
        if test \"x$pa_cv_CFLAGS__Wall\" = xyes; then
          X=1
        fi
    ",
        )));
        let assignment = only(analysis.decisions("X"));
        assert_eq!(assignment.cond, Cond::FALSE);
    }

    #[test]
    fn test_gnu_compiler_variables() {
        // `ac_compiler_gnu` (AC_PROG_CC's own name for `$GCC`) is the compiler atom.
        let analysis = analyze(
            "
        if test x$ac_compiler_gnu = xyes; then
          X=1
        fi
    ",
            IndexMap::new(),
        );
        let assignment = only(analysis.decisions("X"));
        assert_eq!(assignment.cond, Cond::Gnuc);
    }

    // gnulib conditional dependencies

    #[test]
    fn test_m4code_function_body_is_read_where_defined() {
        // bison's gl_INIT (gnulib-tool --conditional-dependencies): the module's m4 code sits in
        // a shell function under `if ! $gl_gnulib_enabled_<hash>`; a static build enables every
        // module, so the AC_LIBOBJ placeholder inside is guarded by the inner test alone.
        let analysis = analyze(
            "
        gl_gnulib_enabled_332607f759618fb73dfc3076748afea7=false
        func_gl_gnulib_m4code_332607f759618fb73dfc3076748afea7 ()
        {
          if ! $gl_gnulib_enabled_332607f759618fb73dfc3076748afea7; then
            if test $HAVE_POSIX_SPAWN = 0 || test $REPLACE_POSIX_SPAWN = 1; then
              __RCCAC_NODE_7__
            fi
            gl_gnulib_enabled_332607f759618fb73dfc3076748afea7=true
          fi
        }
        func_other ()
        {
          __RCCAC_NODE_8__
        }
    ",
            IndexMap::new(),
        );
        assert_eq!(
            analysis.guards[&7],
            disj([
                Cond::eq_by_value("HAVE_POSIX_SPAWN", "0"),
                Cond::eq_by_value("REPLACE_POSIX_SPAWN", "1")
            ])
        );
        assert!(!analysis.guards.contains_key(&8)); // an ordinary function: when it runs is not known
    }

    #[test]
    fn test_sequential_assignments_in_one_branch_spell_out_the_earlier_value() {
        // `X=""` then `X="$X -flag"` inside one branch: the second word's reference to the
        // variable is the value the same branch assigned just before, so the decision list holds
        // two literals under the one condition, the later being the branch's value.
        let analysis = analyze(
            "\
        if test \"$grub_mount_excuse\" = \"\"; then
          FUSE_CFLAGS=\"\"
          FUSE_CFLAGS=\"$FUSE_CFLAGS -DFUSE_USE_VERSION=32\"
        fi
        ",
            IndexMap::new(),
        );
        let decisions = analysis.decisions("FUSE_CFLAGS");
        assert_eq!(decisions.len(), 2);
        let (first, second) = (&decisions[0], &decisions[1]);
        assert_eq!(first.cond, second.cond);
        // The shell's value, leading space included; `translate.literal` strips it when lowering.
        assert_eq!(
            (first.value.clone(), second.value.clone()),
            (Value::lit(""), Value::lit(" -DFUSE_USE_VERSION=32"))
        );
        // The same when the branch's condition is opaque (a command the dataflow does not model):
        // the two statements share their path, whatever it carries.
        let analysis = analyze(
            "\
        if some_command --probe; then
          FUSE_CFLAGS=\"\"
          FUSE_CFLAGS=\"$FUSE_CFLAGS -DFUSE_USE_VERSION=32\"
        fi
        ",
            IndexMap::new(),
        );
        let decisions = analysis.decisions("FUSE_CFLAGS");
        assert_eq!(decisions.len(), 2);
        let (first, second) = (&decisions[0], &decisions[1]);
        assert!(has_unknown(&first.cond) && first.cond == second.cond);
        assert_eq!(first.cond, Cond::unknown("some_command --probe"));
        assert_eq!(second.value, Value::lit(" -DFUSE_USE_VERSION=32"));
    }

    #[test]
    fn test_variable_assigned_only_under_a_condition_is_empty_elsewhere() {
        // `excuse="..."` under one condition, then `test x"$excuse" = x`: when the caller says
        // nothing bound the variable before the body (`unset_empty`), the paths no assignment
        // covers hold the empty value, as an unset shell variable is to `test`, so the emptiness
        // test is the negation of the assigning condition.  Without that word, or for a variable
        // the caller bound, the value before the first assignment is unknown and so is the test.
        let text = "\
        if test \"$ac_cv_lib_fuse\" = no; then
          excuse=\"need the fuse library\"
        fi
        if test x\"$excuse\" = x; then
          FUSE_CFLAGS=\"-DFUSE_USE_VERSION=32\"
        fi
        ";
        let probe = bindings(&[("ac_cv_lib_fuse", Value::probe("ac_cv_lib_fuse"))]);
        let seq = parse_sh(&dedent(text));
        let analysis = Evaluator::new(probe.clone()).with_unset_empty(|_name| true).run(&seq);
        assert_eq!(
            analysis.decisions("FUSE_CFLAGS")[0].cond,
            Cond::truthy("ac_cv_lib_fuse")
        );
        let analysis = Evaluator::new(probe.clone()).run(&seq);
        assert!(has_unknown(&analysis.decisions("FUSE_CFLAGS")[0].cond));
        let mut bound = probe.clone();
        bound.insert("excuse".to_string(), Value::reference("excuse"));
        let analysis = Evaluator::new(bound).with_unset_empty(|_name| true).run(&seq);
        assert!(has_unknown(&analysis.decisions("FUSE_CFLAGS")[0].cond));
    }

    // The port's own: Python behaviour reimplemented here

    #[test]
    fn fnmatchcase_follows_python() {
        for (name, pattern, expected) in [
            ("darwin21", "darwin*", true),
            ("i686", "i?86", true),
            ("linux-gnu", "*-gnu*", true),
            ("", "*", true),
            ("", "?", false),
            ("]", "[]a]", true),
            ("b", "[!]a]", true),
            ("-", "[a-]", true),
            ("-", "[!-a]", false),
            ("b", "[a-z-0]", true),
            ("-", "[a-z-0]", true),
            ("[", "[", true),
            ("x", "[z-a]", false),
            ("x", "[!z-a]", true),
            ("\\", "[\\]", true),
            ("^", "[^a]", true),
            ("c", "[a-b-c-d]", true),
        ] {
            assert_eq!(fnmatchcase(name, pattern), expected, "{name:?} against {pattern:?}");
        }
    }

    #[test]
    fn display_is_the_python_repr() {
        assert_eq!(Cond::TRUE.to_string(), "TRUE");
        assert_eq!(
            conj([Cond::eq("HAVE_X", "0"), neg(Cond::host_os(&["mingw*"]))]).to_string(),
            "And(conds=(Eq(name='HAVE_X', value='0', by_value=False), Not(cond=HostOs(patterns=('mingw*',)))))"
        );
        assert_eq!(Cond::unknown("it's").to_string(), "Unknown(text=\"it's\")");
        assert_eq!(Cond::Gnuc.to_string(), "Gnuc()");
    }

    #[test]
    fn host_condition_splits_the_triple() {
        assert_eq!(
            host_condition("x86_64-*-linux*"),
            conj([Cond::host_cpu(&["x86_64"]), Cond::host_os(&["linux*"])])
        );
        assert_eq!(host_condition("*-apple-darwin*"), Cond::host_os(&["darwin*"]));
        assert_eq!(host_condition("i?86-*"), Cond::host_cpu(&["i?86"]));
        assert_eq!(host_condition("mingw*"), Cond::host_os(&["mingw*"]));
    }
}
