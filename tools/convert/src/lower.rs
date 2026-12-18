//! Lower dataflow conditions to the rules' `requires`/`condition` strings and `select()` arms.
//!
//! The condition grammar (autoconf/private/checker/condition_evaluator.cc): `!`, `&&`, `||`,
//! parentheses, `NAME`, `NAME==VALUE`, `NAME!=VALUE`.  A bare `NAME` is true when the check
//! succeeded and its value is non-empty and not `0`; probe cache variables therefore map
//! `yes`/`no` to truthiness.
//!
//! Host OS atoms cannot be expressed in that grammar; they become `select()` arms keyed by
//! `@platforms//os:*`, following the migration guide's table.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use crate::dataflow as df;
use crate::dataflow::{Cond, Value};

/// One prime implicant over an ordered list of atoms: `Some(true)` / `Some(false)` per atom, None
/// for don't care.
pub type Implicant = Vec<Option<bool>>;

/// `case $host_os` patterns -> Bazel constraint, with a representative `$host_os` string per
/// constraint for evaluating the patterns: (constraint label, representative `$host_os` strings
/// config.guess yields).
///
/// Cygwin is not one of Windows': Bazel builds Windows with MSVC or MinGW, and gnulib keeps
/// `cygwin*` apart from native Windows on purpose.  Other constraints (android, ios, haiku,
/// qnx...) are not modeled: their host_os strings would also match `linux*` / `darwin*` patterns
/// and the rules' conformance tests do not run there.  Patterns only they match are reported as
/// unmatched.
pub const OS_CONSTRAINTS: &[(&str, &[&str])] = &[
    ("@platforms//os:windows", &["mingw32", "mingw64", "windows"]),
    ("@platforms//os:macos", &["darwin23.0.0"]),
    ("@platforms//os:linux", &["linux-gnu", "linux-musl"]),
    ("@platforms//os:freebsd", &["freebsd14.0"]),
    ("@platforms//os:openbsd", &["openbsd7.5"]),
    ("@platforms//os:netbsd", &["netbsd10.0"]),
];

/// `case $host_cpu` patterns -> Bazel constraint: (constraint label, representative `$host_cpu`
/// strings config.guess yields).
pub const CPU_CONSTRAINTS: &[(&str, &[&str])] = &[
    ("@platforms//cpu:x86_64", &["x86_64", "amd64"]),
    ("@platforms//cpu:x86_32", &["i686", "i586", "i486", "i386"]),
    ("@platforms//cpu:aarch64", &["aarch64", "arm64"]),
    ("@platforms//cpu:armv7", &["armv7l", "arm"]),
    ("@platforms//cpu:ppc64le", &["powerpc64le"]),
    ("@platforms//cpu:ppc", &["powerpc", "powerpc64"]),
    ("@platforms//cpu:riscv64", &["riscv64"]),
    ("@platforms//cpu:s390x", &["s390x"]),
    ("@platforms//cpu:mips64", &["mips64", "mips64el"]),
    ("@platforms//cpu:wasm32", &["wasm32"]),
];

/// `$GCC = yes` holds for every compiler Bazel drives but the MSVC-style ones.
pub const NON_GNU_COMPILERS: [&str; 2] = ["@rules_cc//cc/compiler:msvc-cl", "@rules_cc//cc/compiler:clang-cl"];

/// The `select()` arm every other arm falls back to.
pub const DEFAULT_ARM: &str = "//conditions:default";

static ALLCAPS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]*\z").expect("a valid pattern"));
static REPLACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:ac_cv_subst_)?REPLACE_[A-Z0-9_]+\z").expect("a valid pattern"));

/// Every representative `$host_os` string of `OS_CONSTRAINTS`, in table order.
fn all_hosts() -> impl Iterator<Item = &'static str> {
    OS_CONSTRAINTS.iter().flat_map(|(_, hosts)| hosts.iter().copied())
}

/// Every representative `$host_cpu` string of `CPU_CONSTRAINTS`, in table order.
fn all_cpus() -> impl Iterator<Item = &'static str> {
    CPU_CONSTRAINTS.iter().flat_map(|(_, cpus)| cpus.iter().copied())
}

/// The representative `$host_os` an OS select arm stands for (`residual`).
fn os_representative(label: &str) -> Option<&'static str> {
    OS_CONSTRAINTS
        .iter()
        .find(|(constraint, _)| *constraint == label)
        .map(|(_, hosts)| hosts[0])
}

/// The representative `$host_cpu` a CPU select arm stands for (`residual`).
fn cpu_representative(label: &str) -> Option<&'static str> {
    CPU_CONSTRAINTS
        .iter()
        .find(|(constraint, _)| *constraint == label)
        .map(|(_, cpus)| cpus[0])
}

/// What `flag_arms` asks about a project's configure options (`translate::ProjectState`).
pub trait OptionTable {
    /// The `config_setting` label of option `name` with `value`.
    fn label(&mut self, name: &str, value: &str) -> String;

    /// The values other than yes/no the project compares option `name` against.
    fn values(&self, name: &str) -> BTreeSet<String>;

    /// Whether the option's bool_flag is on by default.
    fn default(&self, name: &str) -> bool;
}

/// A condition as the rules see it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lowered {
    /// The condition in the rules' grammar; None when it is unconditional (TRUE) or could not be
    /// expressed (see `unknown`).
    pub expr: Option<String>,
    /// Why the condition could not be expressed.
    pub unknown: Option<String>,
}

impl Lowered {
    /// `Lowered(expr)`: a condition the grammar expresses.
    pub fn of(expr: impl Into<String>) -> Lowered {
        Lowered {
            expr: Some(expr.into()),
            unknown: None,
        }
    }

    /// `Lowered(None)`: the unconditional condition.
    pub fn always() -> Lowered {
        Lowered::default()
    }

    /// `Lowered(None, why)`: a condition the grammar cannot express.
    pub fn unknown(why: impl Into<String>) -> Lowered {
        Lowered {
            expr: None,
            unknown: Some(why.into()),
        }
    }

    /// Whether the condition could be expressed.
    pub fn ok(&self) -> bool {
        self.unknown.is_none()
    }
}

/// Render a host-independent condition in the rules' grammar.
///
/// Compound conditions are minimized first (the path conditions an `if`/`case` tree produces are
/// usually far from their simplest form), and the shorter of the positive and the negated
/// rendering is used.
pub fn expression(cond: &Cond) -> Lowered {
    if matches!(cond, Cond::And { .. } | Cond::Or { .. } | Cond::Not { .. }) && !df::has_unknown(cond) {
        let atoms = df::atoms(cond);
        if !atoms.is_empty() && atoms.len() <= 10 {
            let positive = render_dnf(minimize(cond, &atoms, true).as_deref(), &atoms);
            let negative = render_dnf(minimize(cond, &atoms, false).as_deref(), &atoms);
            let Some(positive) = positive else {
                return Lowered::unknown("never true");
            };
            let Some(negative) = negative else {
                return Lowered::always(); // always true
            };
            if positive.ok()
                && negative.ok()
                && let Some(negative_expr) = &negative.expr
            {
                let negated = if !atomic(negative_expr) {
                    format!("!({negative_expr})")
                } else {
                    format!("!{negative_expr}")
                };
                if negated.chars().count() < positive.expr.as_deref().unwrap_or("").chars().count() {
                    return Lowered::of(negated);
                }
            }
            if positive.ok() {
                return positive;
            }
        }
    }
    structural(cond)
}

/// A truth value per atom for the valuation `bits` (atom `i` is bit `i`).
fn valuation(atoms: &[Cond], bits: u64) -> IndexMap<Cond, bool> {
    atoms
        .iter()
        .enumerate()
        .map(|(i, atom)| (atom.clone(), bits >> i & 1 == 1))
        .collect()
}

/// Prime-implicant cover (Quine-McCluskey) of `cond` (or its negation).
///
/// Returns a list of implicants, each a vector over the atoms with values `Some(true)` /
/// `Some(false)` / None (don't care); `Some(vec![])` means always false, None means always true.
pub fn minimize(cond: &Cond, atoms: &[Cond], polarity: bool) -> Option<Vec<Implicant>> {
    let n = atoms.len();
    let mut minterms: Vec<Implicant> = Vec::new();
    for bits in 0..(1u64 << n) {
        if df::evaluate(cond, &valuation(atoms, bits)) == polarity {
            minterms.push((0..n).map(|i| Some(bits >> i & 1 == 1)).collect());
        }
    }
    if minterms.is_empty() {
        return Some(Vec::new());
    }
    if minterms.len() as u64 == 1u64 << n {
        return None;
    }
    // Combine terms that differ in one position until nothing combines.  Two terms combine
    // exactly when blanking that position makes them equal, so each round buckets the terms by
    // position and blanked form instead of comparing every pair (1024 minterms of ten atoms made
    // half a million pairs a round).
    let mut current: BTreeSet<Implicant> = minterms.iter().cloned().collect();
    let mut primes: BTreeSet<Implicant> = BTreeSet::new();
    while !current.is_empty() {
        let mut buckets: IndexMap<(usize, Implicant), Vec<Implicant>> = IndexMap::new();
        for term in &current {
            for k in 0..n {
                if term[k].is_some() {
                    let mut merged = term.clone();
                    merged[k] = None;
                    buckets.entry((k, merged)).or_default().push(term.clone());
                }
            }
        }
        let mut combined: BTreeSet<Implicant> = BTreeSet::new();
        let mut used: BTreeSet<Implicant> = BTreeSet::new();
        for ((_, merged), terms) in buckets {
            if terms.len() == 2 {
                combined.insert(merged);
                used.extend(terms);
            }
        }
        primes.extend(current.difference(&used).cloned());
        current = combined;
    }

    // Greedy cover of the minterms by the prime implicants.
    let mut remaining: BTreeSet<Implicant> = minterms.into_iter().collect();
    let mut chosen: Vec<Implicant> = Vec::new();
    let mut ordered: Vec<Implicant> = primes.into_iter().collect();
    ordered.sort_by_key(|p| {
        (
            -(p.iter().filter(|v| v.is_none()).count() as i64),
            p.iter()
                .map(|v| match v {
                    None => 2u8,
                    Some(true) => 1,
                    Some(false) => 0,
                })
                .collect::<Vec<u8>>(),
        )
    });
    while !remaining.is_empty() {
        // Python's `max`: the first of the primes covering the most remaining terms.
        let mut best: Option<(&Implicant, usize)> = None;
        for prime in &ordered {
            let count = remaining.iter().filter(|t| covers(prime, t)).count();
            if best.is_none_or(|(_, most)| count > most) {
                best = Some((prime, count));
            }
        }
        let Some((best, count)) = best else {
            break;
        };
        if count == 0 {
            break;
        }
        chosen.push(best.clone());
        remaining.retain(|t| !covers(best, t));
    }
    Some(chosen)
}

/// Whether `prime` covers the minterm `term`: equal wherever `prime` cares.
fn covers(prime: &Implicant, term: &Implicant) -> bool {
    prime.iter().zip(term).all(|(p, t)| p.is_none() || p == t)
}

/// True when the two conditions agree on every valuation of their atoms.
pub fn equivalent(a: &Cond, b: &Cond) -> bool {
    if df::has_unknown(a) || df::has_unknown(b) {
        return a == b;
    }
    let atoms = df::atoms(&Cond::And {
        conds: vec![a.clone(), b.clone()],
    });
    if atoms.len() > 12 {
        return a == b;
    }
    for bits in 0..(1u64 << atoms.len()) {
        let values = valuation(&atoms, bits);
        if df::evaluate(a, &values) != df::evaluate(b, &values) {
            return false;
        }
    }
    true
}

/// The implicants as a disjunction of conjunctions: None when there are no implicants (the
/// condition is always false), `Lowered::always()` for an always-true condition (`minimize` gave
/// None), else the rendering, or the first atom's `Lowered` that could not be expressed.
fn render_dnf(implicants: Option<&[Implicant]>, atoms: &[Cond]) -> Option<Lowered> {
    let Some(implicants) = implicants else {
        return Some(Lowered::always());
    };
    if implicants.is_empty() {
        return None;
    }
    let mut products: Vec<String> = Vec::new();
    for implicant in implicants {
        let mut factors: Vec<String> = Vec::new();
        for (atom, value) in atoms.iter().zip(implicant) {
            let Some(value) = value else {
                continue;
            };
            let literal = if *value {
                atom.clone()
            } else {
                Cond::Not {
                    cond: Box::new(atom.clone()),
                }
            };
            let lowered = structural(&literal);
            if !lowered.ok() {
                return Some(lowered);
            }
            if let Some(expr) = lowered.expr {
                // An always-true factor adds nothing to the conjunction.
                factors.push(expr);
            }
        }
        products.push(factors.join(" && "));
    }
    if products.len() == 1 {
        return Some(Lowered::of(products[0].clone()));
    }
    let wrapped: Vec<String> = products
        .iter()
        .map(|p| {
            if p.contains(" && ") {
                format!("({p})")
            } else {
                p.clone()
            }
        })
        .collect();
    Some(Lowered::of(wrapped.join(" || ")))
}

/// Render a condition structurally (no minimization): the Python `_expression`.
fn structural(cond: &Cond) -> Lowered {
    match cond {
        Cond::TRUE => Lowered::always(),
        Cond::FALSE => Lowered::unknown("never true"),
        Cond::Unknown { text } => Lowered::unknown(text),
        Cond::HostOs { patterns } => Lowered::unknown(format!("host_os in {}", patterns.join("|"))),
        Cond::HostCpu { patterns } => Lowered::unknown(format!("host_cpu in {}", patterns.join("|"))),
        Cond::Gnuc => Lowered::unknown("GCC = yes"),
        Cond::Flag { name } => Lowered::unknown(format!("--enable-{name} given")),
        Cond::FlagValue { name, value } => Lowered::unknown(if value != "no" {
            format!("--enable-{name}={value}")
        } else {
            format!("--enable-{name} not given")
        }),
        Cond::Truthy { name } => Lowered::of(name),
        Cond::Eq { name, value, by_value } => {
            // A probe's yes/no is its success (`test $ac_cv_func_x = yes`, `test $has_a_format =
            // yes` for a guessed M4_VARIABLE 1/0); an ALLCAPS substitution holds the words
            // themselves (gnulib's `test $HAVE_LIBGMP != yes`, where the port substitutes "no").
            let by_value = *by_value || ALLCAPS_RE.is_match(name);
            if df::YES.contains(&value.as_str()) && !by_value {
                return Lowered::of(name);
            }
            if df::NO.contains(&value.as_str()) && !by_value {
                return Lowered::of(format!("!{name}"));
            }
            if value.contains(' ') || value.is_empty() {
                return Lowered::unknown(format!("{name} == {}", df::python_repr(value)));
            }
            if value == "1" && REPLACE_RE.is_match(name) {
                // gnulib's REPLACE_* are "0 or non-zero": a newer gnulib answers 2 where an older
                // gnulib.mk tests `= 1` (REPLACE_REALLOC_FOR_REALLOC_POSIX), and the ports follow
                // the newer one.  `!= 0` holds across that skew; `== 1` would leave realloc.c out.
                return Lowered::of(format!("{name}!=0"));
            }
            Lowered::of(format!("{name}=={value}"))
        }
        Cond::Glob { name, pattern } => Lowered::unknown(format!("{name} matches {pattern}")),
        Cond::Not { cond } => {
            let inner = structural(cond);
            if !inner.ok() {
                return inner;
            }
            let Some(expr) = inner.expr else {
                return Lowered::unknown("never true");
            };
            if atomic(&expr) {
                if let Some(rest) = expr.strip_prefix('!') {
                    return Lowered::of(rest);
                }
                if let Some(rest) = expr.strip_suffix("!=0") {
                    return Lowered::of(format!("{rest}==0"));
                }
                return Lowered::of(format!("!{expr}"));
            }
            Lowered::of(format!("!({expr})"))
        }
        Cond::And { conds } | Cond::Or { conds } => {
            let mut parts: Vec<String> = Vec::new();
            for sub in conds {
                let lowered = structural(sub);
                if !lowered.ok() {
                    return lowered;
                }
                if let Some(expr) = lowered.expr {
                    parts.push(expr);
                }
            }
            if parts.is_empty() {
                return Lowered::always();
            }
            let joiner = if matches!(cond, Cond::And { .. }) {
                " && "
            } else {
                " || "
            };
            let wrapped: Vec<String> = parts
                .into_iter()
                .map(|p| {
                    if atomic(&p) || same_level(&p, joiner) {
                        p
                    } else {
                        format!("({p})")
                    }
                })
                .collect();
            Lowered::of(wrapped.join(joiner))
        }
    }
}

/// Whether a rendered expression is a single atom (no operator, no parenthesis).
fn atomic(expr: &str) -> bool {
    !expr.contains(' ') && !expr.contains('(')
}

/// Whether a rendered expression uses only `joiner`'s connective at its top level.
fn same_level(expr: &str, joiner: &str) -> bool {
    let other = if joiner == " && " { " || " } else { " && " };
    !expr.contains(other)
}

/// The longest `prose` spells a condition out in full.
const PROSE_LIMIT: usize = 160;

/// A condition the rules cannot express, in words, whole: every part named (not only the first
/// one that fails to lower), negations kept, and each option under the switch `switch` gives
/// for its name (`--with-openssl`).  A condition too long to read that way names its first
/// inexpressible part and how many other terms it has.  A condition the rules can express
/// reads as it lowers.
pub fn prose(cond: &Cond, switch: &dyn Fn(&str) -> String) -> String {
    let lowered = expression(cond);
    if lowered.ok() {
        return lowered
            .expr
            .filter(|expr| !expr.is_empty())
            .unwrap_or_else(|| "always".to_string());
    }
    let whole = spelled(cond, switch);
    if whole.chars().count() <= PROSE_LIMIT && !whole.contains('\n') {
        return whole;
    }
    let first = match first_unknown(cond) {
        Some(atom) => spelled(atom, switch),
        None => lowered
            .unknown
            .filter(|unknown| !unknown.is_empty())
            .unwrap_or_else(|| "?".to_string()),
    };
    match df::atoms(cond).len().saturating_sub(1) {
        0 => first,
        1 => format!("{first} (with 1 other term)"),
        others => format!("{first} (with {others} other terms)"),
    }
}

/// The first atom of `cond` the rules cannot express.
fn first_unknown(cond: &Cond) -> Option<&Cond> {
    match cond {
        Cond::Not { cond } => first_unknown(cond),
        Cond::And { conds } | Cond::Or { conds } => conds.iter().find_map(first_unknown),
        atom => (!structural(atom).ok()).then_some(atom),
    }
}

/// `cond` in words, part by part (see `prose`).
fn spelled(cond: &Cond, switch: &dyn Fn(&str) -> String) -> String {
    let nested = |sub: &Cond| match sub {
        Cond::And { .. } | Cond::Or { .. } => format!("({})", spelled(sub, switch)),
        _ => spelled(sub, switch),
    };
    match cond {
        Cond::Flag { name } => format!("{} given", switch(name)),
        Cond::FlagValue { name, value } if value == "no" => format!("{} not given", switch(name)),
        Cond::FlagValue { name, value } => format!("{}={value}", switch(name)),
        Cond::Not { cond: inner } => match &**inner {
            Cond::Flag { name } => format!("{} not given", switch(name)),
            inner if structural(inner).ok() => structural(cond).expr.unwrap_or_default(),
            inner => format!("not ({})", spelled(inner, switch)),
        },
        Cond::And { conds } => conds.iter().map(nested).collect::<Vec<String>>().join(" and "),
        Cond::Or { conds } => conds.iter().map(nested).collect::<Vec<String>>().join(" or "),
        atom => {
            let lowered = structural(atom);
            lowered
                .expr
                .or(lowered.unknown)
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "?".to_string())
        }
    }
}

/// `requires = [...]`: one entry per top-level conjunct.
pub fn requires_list(cond: &Cond) -> Option<Vec<String>> {
    if *cond == Cond::TRUE {
        return Some(Vec::new());
    }
    if let Cond::And { conds } = cond {
        let mut out: Vec<String> = Vec::new();
        for sub in conds {
            let lowered = expression(sub);
            if !lowered.ok() {
                return None;
            }
            if let Some(expr) = lowered.expr
                && !out.contains(&expr)
            {
                out.push(expr);
            }
        }
        return Some(out);
    }
    let lowered = expression(cond);
    if !lowered.ok() {
        return None;
    }
    Some(lowered.expr.into_iter().collect())
}

/// Split a condition with host OS atoms into `select()` arms.
///
/// Returns `{constraint_label: residual condition}` for every constraint one of the patterns
/// matches, plus the default arm with all atoms false.  Conditions without OS atoms come back as
/// `{DEFAULT_ARM: cond}`.
pub fn os_arms(cond: &Cond) -> IndexMap<String, Cond> {
    platform_arms(cond, &df::host_os_atoms(cond), OS_CONSTRAINTS, df::substitute_host_os)
}

/// Split a condition with host CPU atoms into `select()` arms (see `os_arms`).
pub fn cpu_arms(cond: &Cond) -> IndexMap<String, Cond> {
    platform_arms(
        cond,
        &df::host_cpu_atoms(cond),
        CPU_CONSTRAINTS,
        df::substitute_host_cpu,
    )
}

/// `os_arms` / `cpu_arms` over `atoms` (the condition's atoms of that kind), `constraints` (the
/// table of constraint labels and representative strings) and `substitute` (the evaluation of the
/// atoms for one representative, None for none).
fn platform_arms(
    cond: &Cond,
    atoms: &[Cond],
    constraints: &[(&str, &[&str])],
    substitute: fn(&Cond, Option<&str>) -> Cond,
) -> IndexMap<String, Cond> {
    if atoms.is_empty() {
        return IndexMap::from([(DEFAULT_ARM.to_string(), cond.clone())]);
    }
    let mut arms: IndexMap<String, Cond> = IndexMap::new();
    for (label, representatives) in constraints {
        // The first representative any atom matches decides the arm.
        for representative in representatives.iter() {
            if atoms
                .iter()
                .any(|atom| substitute(atom, Some(representative)) == Cond::TRUE)
            {
                arms.insert(label.to_string(), substitute(cond, Some(representative)));
                break;
            }
        }
    }
    arms.insert(DEFAULT_ARM.to_string(), substitute(cond, None));
    arms
}

/// `$GCC = yes`: false for the MSVC-style compilers, true for every other.
pub fn compiler_arms(cond: &Cond) -> IndexMap<String, Cond> {
    let mut arms: IndexMap<String, Cond> = NON_GNU_COMPILERS
        .iter()
        .map(|label| (label.to_string(), df::substitute_gnuc(cond, false)))
        .collect();
    arms.insert(DEFAULT_ARM.to_string(), df::substitute_gnuc(cond, true));
    arms
}

/// `cond` on the platform a select arm stands for (an arm another condition opened).
pub fn residual(_family: &str, label: &str, cond: &Cond) -> Cond {
    if let Some(host) = os_representative(label) {
        return df::substitute_host_os(cond, Some(host));
    }
    if let Some(cpu) = cpu_representative(label) {
        return df::substitute_host_cpu(cond, Some(cpu));
    }
    if label.starts_with("@rules_cc//cc/compiler:") {
        return df::substitute_gnuc(cond, !NON_GNU_COMPILERS.contains(&label));
    }
    cond.clone()
}

/// `cond` on the default arm: no modeled OS or CPU matches, the compiler is GNU-like.
pub fn default_residual(cond: &Cond) -> Cond {
    df::substitute_gnuc(
        &df::substitute_host_cpu(&df::substitute_host_os(cond, None), None),
        true,
    )
}

/// Whether the condition tests the host OS, the host CPU or the compiler.
pub fn platform_atoms(cond: &Cond) -> bool {
    !df::host_os_atoms(cond).is_empty() || !df::host_cpu_atoms(cond).is_empty() || !df::gnuc_atoms(cond).is_empty()
}

/// The configure invocations that put option `name` in each of its flag's states, as (state,
/// the value the option is given with or None for not given): `yes` first, then the other
/// values the project or `cond` compares it against, then the default arm.
pub fn option_invocations(cond: &Cond, name: &str, options: &dyn OptionTable) -> Vec<(String, Option<String>)> {
    let on_by_default = options.default(name);
    let mut values: BTreeSet<String> = options.values(name);
    for atom in df::flag_atoms(cond) {
        if let Cond::FlagValue { name: n, value } = atom
            && n == name
        {
            values.insert(value);
        }
    }
    values.remove("yes");
    values.remove("no");
    let mut invocations: Vec<(String, Option<String>)> = Vec::new();
    invocations.push((
        "yes".to_string(),
        if on_by_default { None } else { Some("yes".to_string()) },
    ));
    for value in &values {
        invocations.push((value.clone(), Some(value.clone())));
    }
    invocations.push((
        DEFAULT_ARM.to_string(),
        if on_by_default { Some("no".to_string()) } else { None },
    ));
    invocations
}

/// The variable an option's state is published under for conditions `select()` cannot key on
/// (`option_variables`).
pub fn option_variable(name: &str) -> String {
    format!("rccac_option_{name}")
}

/// The value `option_variable` holds in a state of `option_invocations`: the state itself,
/// `no` in the default arm.
pub fn option_state(state: &str) -> &str {
    if state == DEFAULT_ARM { "no" } else { state }
}

/// The most invocations of a condition's options `option_variables` goes through.
const OPTION_COMBINATIONS: usize = 256;

/// `cond` with its options read off the options' variables: every combination of the
/// options' states (`option_invocations`) the condition holds in, as the variables holding
/// those states, with what the combination leaves of the condition (the platform, the
/// probes).  States the condition does not tell apart are left out.  What comes back is a
/// condition over results, which `requires` expresses whatever the number of options; None
/// when the options have too many states between them.
pub fn option_variables(cond: &Cond, options: &dyn OptionTable) -> Option<Cond> {
    let names = df::option_names(cond);
    let states: Vec<Vec<(String, Option<String>)>> = names
        .iter()
        .map(|name| option_invocations(cond, name, options))
        .collect();
    let total = states
        .iter()
        .try_fold(1usize, |total, states| total.checked_mul(states.len()))?;
    if total > OPTION_COMBINATIONS {
        return None;
    }
    // One term per combination the condition holds in: the state of each option (None once
    // every state of it agrees) and what is left of the condition.
    let mut terms: Vec<(Vec<Option<usize>>, Cond)> = Vec::new();
    for combination in 0..total {
        let mut rest = combination;
        let mut picked: Vec<Option<usize>> = Vec::new();
        let mut left = cond.clone();
        for (name, states) in names.iter().zip(&states) {
            let at = rest % states.len();
            rest /= states.len();
            left = df::substitute_option(&left, name, states[at].1.as_deref());
            picked.push(Some(at));
        }
        if left != Cond::FALSE {
            terms.push((picked, left));
        }
    }
    loop {
        let mut merged = false;
        for (position, states) in states.iter().enumerate() {
            let mut groups: IndexMap<(Vec<Option<usize>>, Cond), Vec<usize>> = IndexMap::new();
            for (at, (picked, left)) in terms.iter().enumerate() {
                if picked[position].is_none() {
                    continue;
                }
                let mut others = picked.clone();
                others[position] = None;
                groups.entry((others, left.clone())).or_default().push(at);
            }
            let whole: Vec<Vec<usize>> = groups
                .into_values()
                .filter(|group| group.len() == states.len())
                .collect();
            if whole.is_empty() {
                continue;
            }
            let mut gone: BTreeSet<usize> = BTreeSet::new();
            for group in whole {
                terms[group[0]].0[position] = None;
                gone.extend(group[1..].iter().copied());
            }
            let mut at = 0;
            terms.retain(|_| {
                at += 1;
                !gone.contains(&(at - 1))
            });
            merged = true;
        }
        if !merged {
            break;
        }
    }
    Some(df::disj(terms.into_iter().map(|(picked, left)| {
        let mut parts: Vec<Cond> = Vec::new();
        for ((name, states), at) in names.iter().zip(&states).zip(picked) {
            if let Some(at) = at {
                parts.push(Cond::eq_by_value(&option_variable(name), option_state(&states[at].0)));
            }
        }
        parts.push(left);
        df::conj(parts)
    })))
}

/// Split a condition on one configure option into `select()` arms.
///
/// `options.label(name, value)` names the `config_setting` of the option with that value,
/// `options.values(name)` the other values the project compares the option against, and
/// `options.default(name)` whether the bool_flag is on by default.  Each arm is one configure
/// invocation, the one that puts the option in that state by default: for an option off by
/// default the enabled arm is `--enable-x` and the default arm the option not given; for one on
/// by default the enabled arm is the option not given (`enable_x=yes` in its own not-given
/// action) and the default arm `--disable-x`.  Conditions over two different options, or mixing
/// options and platform atoms, are not split (None).  A condition the invocations all agree on
/// (an option off by default compared against `no`: `--enable-x` and the option not given both
/// differ from it) is no split: the one default arm, the option not registered.  `conds` are the
/// conditions the arms will carry when they are not `cond` itself (a decision list's, `cond`
/// their disjunction): the invocations must agree on every one of them.
pub fn flag_arms(cond: &Cond, options: &mut dyn OptionTable, conds: &[Cond]) -> Option<IndexMap<String, Cond>> {
    let names = df::option_names(cond);
    if names.is_empty() {
        return Some(IndexMap::from([(DEFAULT_ARM.to_string(), cond.clone())]));
    }
    if names.len() > 1 || platform_atoms(cond) {
        return None;
    }
    let name = names[0].as_str();
    let invocations = option_invocations(cond, name, options);
    let carried: Vec<&Cond> = if conds.is_empty() {
        vec![cond]
    } else {
        conds.iter().collect()
    };
    let readings: Vec<Vec<Cond>> = invocations
        .iter()
        .map(|(_, given)| {
            carried
                .iter()
                .map(|c| df::substitute_option(c, name, given.as_deref()))
                .collect()
        })
        .collect();
    if readings[1..].iter().all(|reading| *reading == readings[0]) {
        let (_, given) = &invocations[invocations.len() - 1];
        return Some(IndexMap::from([(
            DEFAULT_ARM.to_string(),
            df::substitute_option(cond, name, given.as_deref()),
        )]));
    }
    let mut arms: IndexMap<String, Cond> = IndexMap::new();
    for (value, given) in &invocations {
        let label = if value == DEFAULT_ARM {
            DEFAULT_ARM.to_string()
        } else {
            options.label(name, value)
        };
        arms.insert(label, df::substitute_option(cond, name, given.as_deref()));
    }
    Some(arms)
}

/// `cond` on the platforms a Bazel build has: a host pattern no constraint's representative
/// matches (`osf*`, `*-bsdi4*`, UnixWare) holds on none of them, so it is false.  The checks'
/// select() arms read conditions the same way (`os_arms`, whose default arm matches nothing).
pub fn on_known_hosts(cond: &Cond) -> Cond {
    df::retain_host_patterns(
        cond,
        &|pattern| {
            let atom = Cond::host_os(&[pattern]);
            all_hosts().any(|host| df::substitute_host_os(&atom, Some(host)) == Cond::TRUE)
        },
        &|pattern| {
            let atom = Cond::host_cpu(&[pattern]);
            all_cpus().any(|cpu| df::substitute_host_cpu(&atom, Some(cpu)) == Cond::TRUE)
        },
    )
}

/// Patterns of the OS atoms that no constraint's representative matches.
pub fn unmatched_patterns(cond: &Cond) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for os_atom in df::host_os_atoms(cond) {
        if let Cond::HostOs { patterns } = &os_atom {
            for pattern in patterns {
                let atom = Cond::host_os(&[pattern]);
                if !all_hosts().any(|host| df::substitute_host_os(&atom, Some(host)) == Cond::TRUE) {
                    out.push(pattern.clone());
                }
            }
        }
    }
    for cpu_atom in df::host_cpu_atoms(cond) {
        if let Cond::HostCpu { patterns } = &cpu_atom {
            for pattern in patterns {
                let atom = Cond::host_cpu(&[pattern]);
                if !all_cpus().any(|cpu| df::substitute_host_cpu(&atom, Some(cpu)) == Cond::TRUE) {
                    out.push(pattern.clone());
                }
            }
        }
    }
    out
}

/// `yes`/`no` of a cross-compiling guess, or None.
pub fn guess_value(value: &Value) -> Option<&'static str> {
    if let Value::Lit { text } = value {
        if df::YES.contains(&text.as_str()) {
            return Some("yes");
        }
        if df::NO.contains(&text.as_str()) {
            return Some("no");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::dataflow::{Analysis, Evaluator, conj, disj, neg};
    use crate::shparse as sh;

    #[test]
    fn prose_names_the_whole_condition_and_the_real_switch() {
        let switch = |name: &str| {
            if name == "openssl" {
                "--with-openssl".to_string()
            } else {
                format!("--enable-{name}")
            }
        };
        let osf = Cond::HostOs {
            patterns: vec!["osf*".to_string()],
        };
        let threads = Cond::Flag {
            name: "threads".to_string(),
        };
        let openssl = Cond::Flag {
            name: "openssl".to_string(),
        };
        assert_eq!(prose(&Cond::TRUE, &switch), "always");
        assert_eq!(prose(&Cond::truthy("x"), &switch), "x");
        assert_eq!(prose(&openssl, &switch), "--with-openssl given");
        assert_eq!(prose(&neg(openssl.clone()), &switch), "--with-openssl not given");
        // The negation and the other terms are named, not only the first inexpressible atom.
        let mixed = Cond::And {
            conds: vec![neg(osf.clone()), threads.clone(), Cond::truthy("ac_cv_x")],
        };
        assert_eq!(
            prose(&mixed, &switch),
            "not (host_os in osf*) and --enable-threads given and ac_cv_x"
        );
        let either = Cond::Or {
            conds: vec![mixed.clone(), neg(Cond::truthy("ac_cv_y"))],
        };
        assert_eq!(
            prose(&either, &switch),
            "(not (host_os in osf*) and --enable-threads given and ac_cv_x) or !ac_cv_y"
        );
        // Too long to read whole: the first inexpressible part and the size of the rest.
        let long = Cond::And {
            conds: (0..12)
                .map(|n| Cond::unknown(&format!("test -f some/long/path/number-{n}.c")))
                .collect(),
        };
        assert_eq!(
            prose(&long, &switch),
            "test -f some/long/path/number-0.c (with 11 other terms)"
        );
    }

    /// The parsed shell of a test, which the grammar always accepts.
    fn parse_sh(text: &str) -> sh::Seq {
        sh::parse(text).expect("the test shell parses")
    }

    /// `textwrap.dedent`: the common leading whitespace of the non-blank lines removed, blank
    /// lines emptied.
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

    /// The option registry `flag_arms` consults (ProjectState in the converter).  `registered`
    /// records the names `label` was asked about (the Python test's `_Registering` subclass).
    struct Options {
        /// The option names `label` was asked about, in order.
        registered: Vec<String>,
    }

    impl Options {
        fn new() -> Options {
            Options { registered: Vec::new() }
        }
    }

    impl OptionTable for Options {
        fn label(&mut self, name: &str, value: &str) -> String {
            self.registered.push(name.to_string());
            if value == "yes" {
                format!(":{name}_enabled")
            } else {
                format!(":{name}_{value}")
            }
        }

        fn values(&self, _name: &str) -> BTreeSet<String> {
            BTreeSet::new()
        }

        fn default(&self, _name: &str) -> bool {
            false
        }
    }

    fn arms(pairs: &[(&str, Cond)]) -> IndexMap<String, Cond> {
        pairs
            .iter()
            .map(|(label, cond)| (label.to_string(), cond.clone()))
            .collect()
    }

    fn only<T: Clone>(items: &[T]) -> T {
        assert_eq!(items.len(), 1, "expected exactly one item");
        items[0].clone()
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
        assert_eq!(
            requires_list(&analysis.guards[&2]),
            Some(vec!["!gl_cv_func_strerror_0_works".to_string()])
        );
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
        let arms = os_arms(&first.cond);
        let labels: BTreeSet<&str> = arms.keys().map(String::as_str).collect();
        assert_eq!(
            labels,
            BTreeSet::from(["@platforms//os:windows", "@platforms//os:macos", DEFAULT_ARM])
        );
        assert_eq!(arms["@platforms//os:windows"], Cond::TRUE);
        assert_eq!(arms[DEFAULT_ARM], Cond::FALSE);
        assert_eq!(unmatched_patterns(&first.cond), vec!["solaris*".to_string()]);
        assert_eq!(
            expression(&second.cond).expr.as_deref(),
            Some("HAVE_FCHDIR==0 && !gl_cv_func_open_directory_works")
        );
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
        let replace = analysis.decisions("REPLACE_POSIX_MEMALIGN");
        assert_eq!(replace.len(), 2);
        assert_eq!(
            expression(&replace[0].cond).expr.as_deref(),
            Some("ac_cv_func_posix_memalign && !gl_cv_func_posix_memalign_works")
        );
        // `future*` is a glob on an external variable: not expressible.
        assert!(!expression(&replace[1].cond).ok());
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
            expression(&x.cond).expr.as_deref(),
            Some("GL_GENERATE_ERRNO_H==false && REPLACE_STRERROR_0==0")
        );
        let guesses = analysis.decisions("gl_cv_w");
        assert_eq!(
            guesses.iter().map(|g| guess_value(&g.value)).collect::<Vec<_>>(),
            vec![Some("yes"), Some("yes"), Some("no")]
        );
        let arms = os_arms(&guesses[2].cond);
        assert_eq!(arms[DEFAULT_ARM], Cond::TRUE);
        assert_eq!(arms["@platforms//os:linux"], Cond::FALSE);
        assert_eq!(arms["@platforms//os:windows"], Cond::FALSE);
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
        let arms = flag_arms(&analysis.guards[&3], &mut Options::new(), &[]);
        assert_eq!(
            arms,
            Some(self::arms(&[
                (":dfltcc_enabled", Cond::TRUE),
                (DEFAULT_ARM, Cond::FALSE)
            ]))
        );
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
        let mut options = Options::new();
        assert_eq!(
            flag_arms(&analysis.guards[&1], &mut options, &[]),
            Some(arms(&[(DEFAULT_ARM, Cond::TRUE)]))
        );
        assert_eq!(
            flag_arms(&analysis.guards[&2], &mut options, &[]),
            Some(arms(&[(DEFAULT_ARM, Cond::FALSE)]))
        );
        assert!(options.registered.is_empty());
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
        assert!(df::flag_atoms(&analysis.guards[&1]).contains(&Cond::flag_value("ssl", "openssl")));
        let split = flag_arms(&analysis.guards[&1], &mut Options::new(), &[]);
        assert_eq!(
            split,
            Some(arms(&[
                (":ssl_enabled", Cond::FALSE),
                (":ssl_openssl", Cond::TRUE),
                (DEFAULT_ARM, Cond::FALSE),
            ]))
        );
        assert_eq!(analysis.guards[&2], Cond::host_cpu(&["x86_64", "amd64"]));
        assert_eq!(
            cpu_arms(&analysis.guards[&2]),
            arms(&[("@platforms//cpu:x86_64", Cond::TRUE), (DEFAULT_ARM, Cond::FALSE)])
        );
        assert_eq!(analysis.guards[&3], Cond::Gnuc);
        assert_eq!(
            compiler_arms(&analysis.guards[&3]),
            arms(&[
                ("@rules_cc//cc/compiler:msvc-cl", Cond::FALSE),
                ("@rules_cc//cc/compiler:clang-cl", Cond::FALSE),
                (DEFAULT_ARM, Cond::TRUE),
            ])
        );
        assert_eq!(
            analysis.guards[&4],
            conj([Cond::host_cpu(&["x86_64"]), Cond::host_os(&["linux*"])])
        );
        assert!(platform_atoms(&analysis.guards[&4]));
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
        assert!(matches!(analysis.guards[&9], Cond::Unknown { .. }));
        assert_eq!(requires_list(&analysis.guards[&9]), None);
    }

    /// Whether one of `implicants` covers the minterm `term`.
    fn covered(implicants: &[Implicant], term: &Implicant) -> bool {
        implicants.iter().any(|imp| covers(imp, term))
    }

    #[test]
    fn test_ten_atoms_is_fast_and_equivalent() {
        // libssh2's path conditions reach ten atoms: minimizing one took over twenty seconds per
        // polarity with the pairwise combine (fifty million pairs over eight rounds); the
        // bucketed one takes a fraction of a second for both.  The budget sits between the two
        // with room for a loaded CI runner, which has taken close to three seconds.
        let atoms: Vec<Cond> = (0..10).map(|i| Cond::eq(&format!("v{i}"), "yes")).collect();
        let cond = disj((0..10).map(|i| {
            conj([
                atoms[i].clone(),
                neg(atoms[(i + 1) % 10].clone()),
                atoms[(i + 3) % 10].clone(),
            ])
        }));
        let start = Instant::now();
        let positive = minimize(&cond, &atoms, true);
        let negative = minimize(&cond, &atoms, false);
        assert!(start.elapsed().as_secs_f64() < 20.0);
        let positive = positive.expect("not always true");
        let negative = negative.expect("not always false");
        for bits in 0..(1u64 << 10) {
            let values = valuation(&atoms, bits);
            let expected = df::evaluate(&cond, &values);
            let term: Implicant = atoms.iter().map(|a| Some(values[a])).collect();
            assert_eq!(covered(&positive, &term), expected, "{bits}");
            assert_eq!(covered(&negative, &term), !expected, "{bits}");
        }
    }

    #[test]
    fn test_minimize_merges_adjacent_terms() {
        let (a, b) = (Cond::eq("a", "yes"), Cond::eq("b", "yes"));
        assert_eq!(
            minimize(
                &disj([conj([a.clone(), b.clone()]), conj([a.clone(), neg(b.clone())])]),
                &[a.clone(), b.clone()],
                true
            ),
            Some(vec![vec![Some(true), None]])
        );
        assert_eq!(
            minimize(&disj([a.clone(), neg(a.clone())]), std::slice::from_ref(&a), true),
            None
        );
        assert_eq!(
            minimize(&conj([a.clone(), neg(a.clone())]), std::slice::from_ref(&a), true),
            Some(Vec::new())
        );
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
        // !(A || B) && (C || D), in the normal form the lowering produces.
        assert_eq!(
            expression(&cond).expr.as_deref(),
            Some("!(HAVE_ISWCNTRL==0 || REPLACE_ISWCNTRL!=0 || (!HAVE_ISWBLANK==0 && REPLACE_ISWBLANK==0))"),
            "{cond}"
        );
    }

    #[test]
    fn test_brace_group_alone() {
        let cond = condition("{ test $HAVE_X = 0 || test $REPLACE_X = 1; }");
        // REPLACE_*: zero or not.
        assert_eq!(expression(&cond).expr.as_deref(), Some("HAVE_X==0 || REPLACE_X!=0"));
    }

    #[test]
    fn test_replace_lowers_to_nonzero_and_src_condition_override() {
        // gnulib's REPLACE_* are zero or non-zero: `= 1` lowers to `!= 0` (its negation to
        // `== 0`); other values and HAVE_* stay literal.  NOTE(port): the `src_condition:`
        // override half of the Python test exercises translate's ProjectState and stays there.
        let eq = Cond::eq_by_value;
        assert_eq!(
            expression(&eq("REPLACE_REALLOC_FOR_REALLOC_POSIX", "1"))
                .expr
                .as_deref(),
            Some("REPLACE_REALLOC_FOR_REALLOC_POSIX!=0")
        );
        assert_eq!(
            expression(&neg(eq("REPLACE_FSTAT", "1"))).expr.as_deref(),
            Some("REPLACE_FSTAT==0")
        );
        assert_eq!(
            expression(&eq("ac_cv_subst_REPLACE_FCNTL", "1")).expr.as_deref(),
            Some("ac_cv_subst_REPLACE_FCNTL!=0")
        );
        assert_eq!(expression(&eq("REPLACE_X", "2")).expr.as_deref(), Some("REPLACE_X==2"));
        assert_eq!(
            expression(&eq("HAVE_GETDELIM", "1")).expr.as_deref(),
            Some("HAVE_GETDELIM==1")
        );
    }

    #[test]
    fn test_option_variables_read_several_options() {
        let given = |name: &str, value: &str| df::conj([Cond::flag(name), Cond::flag_value(name, value)]);
        let options = Options::new();
        // `--with-ssl` unless `--enable-pkcs11`: one combination of the two options' states.
        let cond = df::conj([given("ssl", "yes"), df::neg(given("pkcs11", "yes"))]);
        assert_eq!(
            option_variables(&cond, &options),
            Some(df::conj([
                Cond::eq_by_value("rccac_option_ssl", "yes"),
                Cond::eq_by_value("rccac_option_pkcs11", "no"),
            ]))
        );
        assert_eq!(
            requires_list(&option_variables(&cond, &options).expect("two options")),
            Some(vec![
                "rccac_option_ssl==yes".to_string(),
                "rccac_option_pkcs11==no".to_string()
            ])
        );
        // An option the condition holds for in every state is left out; the platform stays.
        let cond = df::conj([
            Cond::host_os(&["linux*"]),
            given("tls", "yes"),
            df::disj([given("ssl", "yes"), df::neg(Cond::flag("ssl"))]),
        ]);
        assert_eq!(
            option_variables(&cond, &options),
            Some(df::conj([
                Cond::eq_by_value("rccac_option_tls", "yes"),
                Cond::host_os(&["linux*"]),
            ]))
        );
        // A value the condition names is a state of its own.
        let cond = df::conj([given("ssl", "auto"), given("tls", "yes")]);
        assert_eq!(
            option_variables(&cond, &options),
            Some(df::conj([
                Cond::eq_by_value("rccac_option_ssl", "auto"),
                Cond::eq_by_value("rccac_option_tls", "yes"),
            ]))
        );
    }
}
