//! The gnulib ports as text, for a project that carries its checks itself.
//!
//! Every rule of `//gnulib/m4/*` and `//gnulib/macros/*` is lifted from its BUILD file verbatim
//! (`lift_file`: the source text of each attribute, the `load()`s and the module constants it
//! uses), so a converted project may declare the ports it depends on as targets of its own
//! (`convert --inline-checks`, `mirror`) and compile their checks under its own `conlyopts` and
//! `cxxopts`: a dependency's checks run in the dependency's configuration, which knows nothing of
//! the project's pins, and gnulib's gl_C_BOOL then answers for the toolchain's default mode while
//! the project compiles in another.  Each check's JSON is the one the port produces, so the
//! content cache still matches the toolchain's results wherever the flags agree.
//!
//! The BUILD files are the only source: the converter lifts them from the checkout `bazel run`
//! started in (or the one `--index` names) at every run, so an entry carries the ports of the
//! tree it was generated from, the one its rules version names.  `//autoconf/tests/ports_mirror`
//! declares every lifted rule again through the same emitter (`bazel run
//! //tools/convert:update_index` writes its BUILD) and compares the evaluated attributes with the
//! port's, so a port the lift cannot reproduce, or a mirror that fell behind its port, fails
//! there.  `//autoconf/...` targets stay dependencies: they are the macro ports every project
//! shares.

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::emit::{load_statement, quote};
use crate::ir::{Assign, AttrValue, CheckItem, Dep, Package, Raw, Rule, Statement, Target};
use crate::starlark::{
    self, Constant, Expr, ExprKind, StmtKind, Token, TokenKind, Value, get_source_segment, literal_eval,
    literal_eval_expr, python_repr, tokenize, unparse, walk_expr,
};

/// The packages whose rules a project mirrors; a dependency anywhere else stays a dependency.
pub const MIRRORED: [&str; 2] = ["gnulib/m4/", "gnulib/macros/"];

/// The rule symbols a port BUILD calls -> the kind the mirror is declared with.  The ports use
/// the toolchain's cache rule; a project's mirror is a plain `autoconf`, which consults that cache.
const RULE_KINDS: [(&str, &str); 4] = [
    ("autoconf_cache", "autoconf"),
    ("autoconf", "autoconf"),
    ("autoconf_defaults", "autoconf_defaults"),
    ("selects.config_setting_group", "selects.config_setting_group"),
];

/// Where a mirrored rule other than `autoconf` is loaded from (`autoconf` comes with the package).
const LOAD_FILES: [(&str, &str); 2] = [
    ("autoconf_defaults", "//autoconf:autoconf_defaults.bzl"),
    ("selects.config_setting_group", "@bazel_skylib//lib:selects.bzl"),
];

/// The name a loaded symbol goes by in a mirror, where the ports' files differ (one loads
/// gnulib's `macros` bare, which would shadow autoconf's).
const CANONICAL_ALIASES: [((&str, &str), &str); 2] = [
    (("//gnulib:macros.bzl", "macros"), "gl_macros"),
    (("//gnulib:macros.bzl", "checks"), "gl_checks"),
];

/// Label-list attributes, rewritten label by label; every other attribute is text.
const DEP_ATTRS: [&str; 2] = ["deps", "default_deps"];

/// Labels of no repository: a `//` label elsewhere is this repository's and gets the repo in front.
const UNPREFIXED: [&str; 2] = ["//conditions:", "//visibility:"];

/// The kind a port's rule symbol is mirrored as, None for a symbol the lift does not carry.
fn rule_kind(symbol: &str) -> Option<&'static str> {
    RULE_KINDS.iter().find(|(s, _)| *s == symbol).map(|(_, kind)| *kind)
}

/// A port BUILD the lift cannot reproduce exactly.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LiftError(pub String);

/// What lifting a checkout can fail with: a BUILD the lift cannot reproduce, or a directory or
/// file that cannot be read (Python's uncaught `OSError`).
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A port BUILD the lift cannot reproduce exactly.
    #[error(transparent)]
    Lift(#[from] LiftError),
    /// A BUILD file or a ports directory could not be read.
    #[error("{path}: {source}")]
    Io {
        /// The path that could not be read.
        path: String,
        /// The underlying error.
        source: std::io::Error,
    },
}

/// One rule call of a port BUILD file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortRule {
    /// The port's package (`gnulib/m4/c-bool`).
    pub package: String,
    /// A key of `RULE_KINDS`' values: `autoconf`, `autoconf_defaults`, `selects.config_setting_group`.
    pub kind: String,
    /// The rule's `name`.
    pub name: String,
    /// Attribute -> its source text, verbatim, in file order; `name` and `visibility` left out.
    pub attrs: IndexMap<String, String>,
    /// The loaded symbols and module constants the attribute texts refer to.
    pub uses: Vec<String>,
    /// Whether the port declares the rule `//visibility:public`: what a project may depend on.
    pub public: bool,
}

impl PortRule {
    /// The rule's label (`//gnulib/m4/c-bool:c-bool`).
    pub fn label(&self) -> String {
        format!("//{}:{}", self.package, self.name)
    }

    /// The mirror's `name`: the upstream label flattened, slashes kept (`gnulib/m4/c-bool/c-bool`).
    pub fn mirror_name(&self) -> String {
        format!("{}/{}", self.package, self.name)
    }
}

/// A port BUILD file: its loads, module constants and rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortFile {
    /// The package (`gnulib/m4/inttypes`).
    pub package: String,
    /// Local alias -> (file label, symbol) of every `load()`; a package-relative file is absolute.
    pub loads: IndexMap<String, (String, String)>,
    /// Module-level `NAME = value`: name -> the value's source text.
    pub constants: IndexMap<String, String>,
    /// Constant -> the loaded symbols and constants its value refers to.
    pub constant_uses: IndexMap<String, Vec<String>>,
    /// The rule calls, in file order.
    pub rules: Vec<PortRule>,
}

impl PortFile {
    /// An empty file of `package`.
    pub fn new(package: impl Into<String>) -> Self {
        Self {
            package: package.into(),
            loads: IndexMap::new(),
            constants: IndexMap::new(),
            constant_uses: IndexMap::new(),
            rules: Vec::new(),
        }
    }

    /// The names of the file's rules.
    pub fn rule_names(&self) -> IndexSet<String> {
        self.rules.iter().map(|rule| rule.name.clone()).collect()
    }
}

/// The rules of a port BUILD file, each attribute as the text it is written as.
///
/// Fails with `LiftError` for anything but a docstring, `load()`s, `NAME = value` constants and
/// keyword-only rule calls with a literal `name`: the lift reproduces, it never approximates.
pub fn lift_file(package: &str, text: &str) -> Result<PortFile, LiftError> {
    // NOTE(port): the parse error's text is `starlark_syntax`'s, not Python's `SyntaxError`.
    let tree = starlark::parse(text).map_err(|error| LiftError(format!("//{package}:BUILD.bazel: {error}")))?;
    let mut file = PortFile::new(package);
    for node in &tree.body {
        match &node.kind {
            StmtKind::Expr(expr) if matches!(expr.kind, ExprKind::Constant(Constant::Str(_))) => {
                continue; // the docstring
            }
            // NOTE(port): Python sees `load()` as a call; the Starlark parser gives it a
            // statement of its own, with literal arguments only (anything else fails the parse).
            StmtKind::Load { module, args } => lift_load(&mut file, module, args),
            StmtKind::Expr(expr) if expr.as_call().is_some() => {
                let rule = lift_rule(&file, text, expr)?;
                file.rules.push(rule);
            }
            StmtKind::Assign { targets, value } if targets.len() == 1 && targets[0].as_name().is_some() => {
                let name = targets[0].as_name().expect("checked above").to_string();
                let Some(segment) = get_source_segment(text, value.pos) else {
                    return Err(LiftError(format!("//{package}:BUILD.bazel: no source for {name}")));
                };
                file.constants.insert(name.clone(), segment.to_string());
                let uses = names_used(value, &file);
                file.constant_uses.insert(name, uses);
            }
            _ => {
                return Err(LiftError(format!(
                    "//{package}:BUILD.bazel:{}: a statement the lift does not carry",
                    node.pos.lineno
                )));
            }
        }
    }
    Ok(file)
}

/// Note a `load()`'s symbols under their local names; a `:file.bzl` is the package's own.
fn lift_load(file: &mut PortFile, module: &str, args: &[(String, String)]) {
    let label = if module.starts_with(':') {
        format!("//{}{}", file.package, module)
    } else {
        module.to_string()
    };
    for (local, their) in args {
        file.loads.insert(local.clone(), (label.clone(), their.clone()));
    }
}

/// One rule call as a `PortRule`: its kind, name, attribute texts and visibility.
fn lift_rule(file: &PortFile, text: &str, call: &Expr) -> Result<PortRule, LiftError> {
    let (func, args, keywords) = call.as_call().expect("lift_rule is given a call");
    let lineno = call.pos.lineno;
    let func_name = unparse(func);
    let symbol = match file.loads.get(&func_name) {
        Some((_, symbol)) => symbol.as_str(),
        None => func_name.as_str(),
    };
    let Some(kind) = rule_kind(symbol) else {
        return Err(LiftError(format!(
            "//{}:BUILD.bazel:{lineno}: a {func_name}() rule the lift does not carry",
            file.package
        )));
    };
    if !args.is_empty() {
        return Err(LiftError(format!(
            "//{}:BUILD.bazel:{lineno}: {func_name}() with positional arguments",
            file.package
        )));
    }
    let mut name: Option<String> = None;
    let mut attrs: IndexMap<String, String> = IndexMap::new();
    let mut uses: BTreeSet<String> = BTreeSet::new();
    let mut public = false;
    for keyword in keywords {
        if keyword.arg.as_deref() == Some("name") {
            let Some(literal) = keyword.value.as_str() else {
                return Err(LiftError(format!(
                    "//{}:BUILD.bazel:{lineno}: {func_name}() with a computed name",
                    file.package
                )));
            };
            name = Some(literal.to_string());
            continue;
        }
        if keyword.arg.as_deref() == Some("visibility") {
            let visibility = literal_eval_expr(&keyword.value)
                .map_err(|_| LiftError(format!("//{}:BUILD.bazel:{lineno}: computed visibility", file.package)))?;
            public = matches!(&visibility, Value::List(items)
                if items.iter().any(|item| item.as_str() == Some("//visibility:public")));
            continue;
        }
        let Some(arg) = &keyword.arg else {
            return Err(LiftError(format!(
                "//{}:BUILD.bazel:{lineno}: {func_name}(**kwargs)",
                file.package
            )));
        };
        let Some(segment) = get_source_segment(text, keyword.value.pos) else {
            return Err(LiftError(format!(
                "//{}:BUILD.bazel:{lineno}: no source for {arg}",
                file.package
            )));
        };
        attrs.insert(arg.clone(), segment.to_string());
        uses.extend(names_used(&keyword.value, file));
    }
    let Some(name) = name else {
        return Err(LiftError(format!(
            "//{}:BUILD.bazel:{lineno}: {func_name}() without a name",
            file.package
        )));
    };
    Ok(PortRule {
        package: file.package.clone(),
        kind: kind.to_string(),
        name,
        attrs,
        uses: uses.into_iter().collect(),
        public,
    })
}

/// The loaded symbols and constants an expression refers to (`checks.AC_DEFINE` uses `checks`).
fn names_used(node: &Expr, file: &PortFile) -> Vec<String> {
    let found: BTreeSet<String> = walk_expr(node)
        .into_iter()
        .filter_map(Expr::as_name)
        .filter(|name| file.loads.contains_key(*name) || file.constants.contains_key(*name))
        .map(str::to_string)
        .collect();
    found.into_iter().collect()
}

/// Every mirrored package of a checkout, by package path.
pub fn lift_workspace(root: &Path) -> Result<IndexMap<String, PortFile>, Error> {
    let io = |path: &Path, source: std::io::Error| Error::Io {
        path: path.to_string_lossy().into_owned(),
        source,
    };
    let mut files = IndexMap::new();
    for base in MIRRORED {
        let directory = root.join(base.trim_end_matches('/'));
        if !directory.is_dir() {
            continue;
        }
        let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(&directory)
            .map_err(|e| io(&directory, e))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<_, _>>()
            .map_err(|e| io(&directory, e))?;
        entries.sort();
        for entry in entries {
            let build = entry.join("BUILD.bazel");
            if entry.is_dir() && build.is_file() {
                let name = entry
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let package = format!("{base}{name}");
                let text = std::fs::read_to_string(&build).map_err(|e| io(&build, e))?;
                files.insert(package.clone(), lift_file(&package, &text)?);
            }
        }
    }
    Ok(files)
}

/// The lifted ports of one checkout, by package and by label.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PortSnapshot {
    /// Package -> its lifted file.
    pub files: IndexMap<String, PortFile>,
    /// Rule label -> the rule, across every file.
    pub rules: IndexMap<String, PortRule>,
}

impl PortSnapshot {
    /// The snapshot of `files`.
    pub fn new(files: impl IntoIterator<Item = PortFile>) -> Self {
        let files: IndexMap<String, PortFile> = files.into_iter().map(|f| (f.package.clone(), f)).collect();
        let rules = files
            .values()
            .flat_map(|f| f.rules.iter().map(|r| (r.label(), r.clone())))
            .collect();
        Self { files, rules }
    }

    /// The snapshot of a checkout's mirrored packages.
    pub fn from_workspace(root: &Path) -> Result<Self, Error> {
        Ok(Self::new(lift_workspace(root)?.into_values()))
    }

    /// A dependency label as a port spells it -> the rule's label (`//gnulib/m4/c-bool` is
    /// the package's target of its own name).
    pub fn resolve(&self, label: &str) -> String {
        let label = match label.split_once("//") {
            Some((_, rest)) => format!("//{rest}"),
            None => label.to_string(),
        };
        let body = label.char_indices().nth(2).map_or("", |(i, _)| &label[i..]);
        let (package, name) = body.split_once(':').unwrap_or((body, ""));
        let name = if name.is_empty() {
            package.rsplit('/').next().unwrap_or(package)
        } else {
            name
        };
        format!("//{package}:{name}")
    }
}

/// Whether a dependency label names a port a project mirrors.
pub fn is_mirrored(label: &str) -> bool {
    let Some((_, rest)) = label.split_once("//") else {
        return false;
    };
    let package = rest.split(':').next().unwrap_or(rest);
    MIRRORED.iter().any(|base| package.starts_with(base))
}

/// What a package declares to carry a set of ports itself (`mirror`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Mirrored {
    /// The ports' module constants, renamed after their package.
    pub constants: Vec<Assign>,
    /// The `autoconf` mirrors; the package's standard pins apply to them as to its own targets.
    pub targets: Vec<Target>,
    /// The `autoconf_defaults` and config-setting mirrors.
    pub rules: Vec<Rule>,
    /// `load()` statements the mirrors' texts need beyond the package's own.
    pub loads: Vec<String>,
    /// Port label -> the mirror's label (`:gnulib/m4/c-bool/c-bool`).
    pub labels: IndexMap<String, String>,
}

/// The state of `mirror`'s walk over the ports: what is queued and what is done, and the
/// label mapping that queues what it meets.
struct Walk<'a> {
    /// The ports being mirrored.
    ports: &'a PortSnapshot,
    /// The repository prefix of a label that stays a dependency.
    repo: &'a str,
    /// The prefix of a mirror's label.
    local: &'a str,
    /// Rule labels still to declare, in the order they were met.
    queue: VecDeque<String>,
    /// Rule labels declared already.
    seen: IndexSet<String>,
}

impl Walk<'_> {
    /// An absolute label as a project spells it -> the mirror's label when it names a port
    /// (queued when new), the dependency's label with `repo` in front otherwise.
    fn label_for(&mut self, label: &str) -> Result<String, LiftError> {
        if !is_mirrored(label) {
            return Ok(
                if label.starts_with("//") && !UNPREFIXED.iter().any(|prefix| label.starts_with(prefix)) {
                    format!("{}{label}", self.repo)
                } else {
                    label.to_string()
                },
            );
        }
        let resolved = self.ports.resolve(label);
        let Some(rule) = self.ports.rules.get(&resolved) else {
            return Err(LiftError(format!("{label}: no such port rule in the checkout")));
        };
        if !self.seen.contains(&resolved) {
            self.queue.push_back(resolved.clone());
        }
        Ok(format!("{}{}", self.local, rule.mirror_name()))
    }

    /// `label_for` of a label as a port of `package` spells it.
    fn labels(&mut self, package: &str, label: &str) -> Result<String, LiftError> {
        self.label_for(&absolute(package, label))
    }
}

/// The ports reachable from `roots` (dependency labels, as a project spells them), each as a
/// rule of the calling package: `autoconf` mirrors of the checks, `autoconf_defaults` mirrors of
/// the defaults, config-setting mirrors of the selects' keys.  Labels among the mirrored
/// packages become the mirrors' (`local` in front of the flattened name); every other label
/// gets `repo` in front, as a dependency of the project.  Attribute texts are the ports' own,
/// with the ports' local labels, load aliases and constants renamed to the package's.
pub fn mirror<'a>(
    ports: &PortSnapshot,
    roots: impl IntoIterator<Item = &'a str>,
    repo: &str,
    local: &str,
) -> Result<Mirrored, LiftError> {
    let mut out = Mirrored::default();
    let mut walk = Walk {
        ports,
        repo,
        local,
        queue: roots
            .into_iter()
            .filter(|label| is_mirrored(label))
            .map(|label| ports.resolve(label))
            .collect(),
        seen: IndexSet::new(),
    };
    let mut constants_done: BTreeSet<(String, String)> = BTreeSet::new();
    let mut load_lines: BTreeSet<String> = BTreeSet::new();

    while let Some(label) = walk.queue.pop_front() {
        if !walk.seen.insert(label.clone()) {
            continue;
        }
        let Some(rule) = ports.rules.get(&label) else {
            return Err(LiftError(format!("{label}: no such port rule in the checkout")));
        };
        let file = &ports.files[&rule.package];
        out.labels
            .insert(label.clone(), format!("{local}{}", rule.mirror_name()));
        let (names, needed_constants, mut needed_loads) = renames(file, &rule.uses);
        let package = file.package.as_str();
        let mut labels = |label: &str| walk.labels(package, label);

        for constant in &needed_constants {
            if !constants_done.insert((file.package.clone(), constant.clone())) {
                continue;
            }
            let constant_uses = file.constant_uses.get(constant).map(Vec::as_slice).unwrap_or(&[]);
            let (c_names, _, c_loads) = renames(file, constant_uses);
            needed_loads.extend(c_loads);
            let mut assign = Assign::new(
                constant_name(&file.package, constant),
                Raw::new(rewrite(&file.constants[constant], &c_names, &mut labels)?),
            );
            assign.comments = vec![format!("{repo}//{}:BUILD.bazel", file.package)];
            out.constants.push(assign);
        }
        load_lines.extend(
            needed_loads
                .iter()
                .map(|(path, entry)| load_statement(path, std::slice::from_ref(entry), repo)),
        );
        let mut attrs: IndexMap<String, String> = IndexMap::new();
        for (key, text) in &rule.attrs {
            if !DEP_ATTRS.contains(&key.as_str()) {
                attrs.insert(key.clone(), rewrite(text, &names, &mut labels)?);
            }
        }
        let mut deps: IndexMap<&str, (Option<Vec<String>>, String)> = IndexMap::new();
        for key in DEP_ATTRS {
            if rule.attrs.contains_key(key) {
                deps.insert(key, dep_attr(rule, key, &mut labels)?);
            }
        }
        let comment = format!("{repo}{}", rule.label());
        if rule.kind == "autoconf" {
            let (plain_deps, deps_text) = deps.get("deps").cloned().unwrap_or((Some(Vec::new()), String::new()));
            let (plain_defaults, defaults_text) = deps
                .get("default_deps")
                .cloned()
                .unwrap_or((Some(Vec::new()), String::new()));
            let mut target = Target::new(rule.mirror_name());
            target.checks = match attrs.shift_remove("checks") {
                Some(checks) => vec![CheckItem::Raw(Raw::new(checks))],
                None => Vec::new(),
            };
            target.deps = plain_deps.iter().flatten().map(Dep::new).collect();
            target.deps_suffix = if plain_deps.is_none() {
                vec![deps_text]
            } else {
                Vec::new()
            };
            target.default_deps = plain_defaults.iter().flatten().map(Dep::new).collect();
            target.default_deps_suffix = if plain_defaults.is_none() {
                vec![defaults_text]
            } else {
                Vec::new()
            };
            target.comments = vec![comment];
            target.visibility = "//visibility:private".to_string();
            target.helper = true;
            target.attrs = attrs
                .into_iter()
                .map(|(key, text)| (key, AttrValue::Raw(Raw::new(text))))
                .collect();
            out.targets.push(target);
        } else {
            let mut rule_attrs: IndexMap<String, AttrValue> = attrs
                .into_iter()
                .map(|(key, text)| (key, AttrValue::Raw(Raw::new(text))))
                .collect();
            for (key, (plain, text)) in deps {
                let value = match plain {
                    Some(plain) => AttrValue::strings(plain),
                    None => AttrValue::Raw(Raw::new(text)),
                };
                rule_attrs.insert(key.to_string(), value);
            }
            rule_attrs.insert("visibility".to_string(), AttrValue::strings(["//visibility:private"]));
            let load_from = LOAD_FILES
                .iter()
                .find(|(kind, _)| *kind == rule.kind)
                .map(|(_, file)| (*file).to_string())
                .expect("every mirrored kind but autoconf has a load file");
            let mut mirrored = Rule::new(rule.kind.clone(), rule.mirror_name());
            mirrored.attrs = rule_attrs;
            mirrored.comments = vec![comment];
            mirrored.load_from = Some(load_from);
            mirrored.load_symbol = rule
                .kind
                .contains('.')
                .then(|| rule.kind.split('.').next().unwrap_or_default().to_string());
            out.rules.push(mirrored);
        }
    }
    out.loads = load_lines.into_iter().collect();
    Ok(out)
}

/// A `deps` / `default_deps` attribute: the labels, mapped, when it is a literal list (None
/// otherwise: a list plus a `select()`), and the attribute's text with every label mapped.
fn dep_attr(
    rule: &PortRule,
    key: &str,
    labels: &mut dyn FnMut(&str) -> Result<String, LiftError>,
) -> Result<(Option<Vec<String>>, String), LiftError> {
    let text = &rule.attrs[key];
    let rewritten = rewrite(text, &IndexMap::new(), labels)?;
    let Ok(Value::List(items)) = literal_eval(text) else {
        return Ok((None, rewritten));
    };
    let mut strings: Vec<&str> = Vec::new();
    for item in &items {
        match item.as_str() {
            Some(s) => strings.push(s),
            None => return Ok((None, rewritten)),
        }
    }
    let mapped = strings.into_iter().map(labels).collect::<Result<Vec<_>, _>>()?;
    Ok((Some(mapped), rewritten))
}

/// A label as a port spells it -> absolute (`:defaults` of `gnulib/m4/x` is `//gnulib/m4/x:defaults`).
fn absolute(package: &str, label: &str) -> String {
    if label.starts_with(':') {
        format!("//{package}{label}")
    } else {
        label.to_string()
    }
}

/// A string literal that is a label: `:x`, `//pkg`, `//pkg:x`, `@repo//pkg:x` (`@VAR@` and C
/// text are not).
static LABEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:(@[\w~.-]*)?//[\w./+-]*(:[\w./+-]+)?|:[\w./+-]+)\z").expect("a valid pattern"));

/// Whether `value` is a label (`LABEL_RE` over the whole string).
pub fn is_label(value: &str) -> bool {
    LABEL_RE.is_match(value)
}

/// A port's module constant renamed after its package, in the case the port spells it
/// (buildifier wants UPPER_SNAKE_CASE or lower_snake_case throughout): `_DECL_INCLUDES` of
/// `gnulib/m4/x` is `_GNULIB_M4_X_DECL_INCLUDES`, `_fu_cv_sys_stat_statvfs_include` of
/// `gnulib/m4/fsusage` is `_gnulib_m4_fsusage_fu_cv_sys_stat_statvfs_include`.
fn constant_name(package: &str, name: &str) -> String {
    let slug: String = package
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    let bare = name.trim_start_matches('_');
    let slug = if bare == bare.to_uppercase() {
        slug.to_uppercase()
    } else {
        slug.to_lowercase()
    };
    if name.starts_with('_') {
        format!("_{slug}_{bare}")
    } else {
        format!("{slug}_{name}")
    }
}

/// For an attribute text of `file`: the identifier renames (load aliases to their canonical
/// names, constants to their package-qualified names), the constants it needs and the
/// `load()`s (file, entry) it needs.
#[allow(clippy::type_complexity)]
fn renames(file: &PortFile, uses: &[String]) -> (IndexMap<String, String>, Vec<String>, BTreeSet<(String, String)>) {
    let mut names: IndexMap<String, String> = IndexMap::new();
    let mut constants: Vec<String> = Vec::new();
    let mut loads: BTreeSet<(String, String)> = BTreeSet::new();
    let mut pending: Vec<String> = uses.to_vec();
    let mut done: IndexSet<String> = IndexSet::new();
    while let Some(used) = pending.pop() {
        if !done.insert(used.clone()) {
            continue;
        }
        if file.constants.contains_key(&used) {
            constants.push(used.clone());
            names.insert(used.clone(), constant_name(&file.package, &used));
            if let Some(more) = file.constant_uses.get(&used) {
                pending.extend(more.iter().cloned());
            }
            continue;
        }
        if let Some((path, symbol)) = file.loads.get(&used) {
            if rule_kind(symbol).is_some() {
                continue; // the rule symbols come with the package's own loads
            }
            let canonical = CANONICAL_ALIASES
                .iter()
                .find(|((p, s), _)| p == path && s == symbol)
                .map_or(symbol.as_str(), |(_, canonical)| canonical);
            if canonical != used {
                names.insert(used.clone(), canonical.to_string());
            }
            let entry = if canonical == symbol {
                quote(symbol)
            } else {
                format!("{canonical} = {}", quote(symbol))
            };
            loads.insert((path.clone(), entry));
        }
    }
    constants.sort();
    (names, constants, loads)
}

/// One replacement of `rewrite`: the `(row, column)` it starts and ends at, and the new text.
type Edit = ((usize, usize), (usize, usize), String);

/// The byte offset of character column `col` in `line` (its end when the line is shorter).
fn byte_index(line: &str, col: usize) -> usize {
    line.char_indices().nth(col).map_or(line.len(), |(i, _)| i)
}

/// `text` with every label literal passed through `labels` and every identifier in `names`
/// renamed, token by token; everything else, string contents included, byte for byte.
fn rewrite(
    text: &str,
    names: &IndexMap<String, String>,
    labels: &mut dyn FnMut(&str) -> Result<String, LiftError>,
) -> Result<String, LiftError> {
    let tokens = tokenize(text).map_err(|error| {
        let head: String = text.chars().take(40).collect();
        LiftError(format!("cannot tokenize {}: {error}", python_repr(&head)))
    })?;
    // NOTE(port): Python's `splitlines(keepends=True)`; the tokenizer counts rows by `\n`, so
    // the lines are split the same way here.
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
    let mut edits: Vec<Edit> = Vec::new();
    let mut previous: Option<&Token> = None;
    for token in &tokens {
        if token.kind == TokenKind::String && token.start.0 == token.end.0 {
            if let Ok(Value::Str(value)) = literal_eval(&token.string)
                && is_label(&value)
            {
                let replacement = labels(&value)?;
                if replacement != value {
                    edits.push((token.start, token.end, quote(&replacement)));
                }
            }
        } else if token.kind == TokenKind::Name
            && let Some(renamed) = names.get(&token.string)
            && !matches!(previous, Some(p) if p.kind == TokenKind::Op && p.string == ".")
        {
            edits.push((token.start, token.end, renamed.clone()));
        }
        previous = Some(token);
    }
    for ((row, col), (_, end), replacement) in edits.iter().rev() {
        let line = &lines[row - 1];
        let (start, stop) = (byte_index(line, *col), byte_index(line, *end));
        lines[row - 1] = format!("{}{replacement}{}", &line[..start], &line[stop..]);
    }
    Ok(lines.concat())
}

/// The package that declares every lifted rule again and compares it with the port.
pub const MIRROR_TEST_PACKAGE: &str = "autoconf/tests/ports_mirror";

/// The BUILD of `MIRROR_TEST_PACKAGE`: a mirror of every port rule, as `mirror` declares them
/// for a project (in-repo labels), and one `ports_mirror_test` over the public ones.  Rendered
/// by `update_index`, so the test exercises the emitter the converter uses.
pub fn mirror_test_package(ports: &PortSnapshot, command: &str) -> Result<Package, LiftError> {
    let mut roots: Vec<&str> = ports.rules.keys().map(String::as_str).collect();
    roots.sort();
    let mirrored = mirror(ports, roots, "", ":")?;
    // The test names the public rules, what a project may depend on; the private ones (a
    // port's `:defaults`, its helpers, its config settings) are reached through them, as the
    // mirrors reach theirs, and compared along the way.
    let public: IndexSet<&String> = ports
        .rules
        .iter()
        .filter(|(_, rule)| rule.public)
        .map(|(label, _)| label)
        .collect();
    let mut package = Package::new(
        MIRROR_TEST_PACKAGE,
        format!(
            "# @generated: every rule of the gnulib ports, declared again as `convert --inline-checks`\n\
             # declares it for a project, and compared with the port it mirrors.\n\
             # Regenerate with `{command}`; do not edit."
        ),
    );
    package
        .before
        .extend(mirrored.constants.into_iter().map(Statement::Assign));
    package.targets.extend(mirrored.targets);
    package.after.extend(mirrored.rules.into_iter().map(Statement::Rule));
    package.loads.extend(mirrored.loads);
    let mut pairs: Vec<(String, String)> = mirrored
        .labels
        .into_iter()
        .filter(|(port, _)| public.contains(port))
        .collect();
    pairs.sort();
    let mut test = Rule::new("ports_mirror_test", "ports_mirror_test");
    test.attrs.insert(
        "mirrors".to_string(),
        AttrValue::strings(pairs.iter().map(|(_, mirror_label)| mirror_label.clone())),
    );
    test.attrs.insert(
        "ports".to_string(),
        AttrValue::strings(pairs.iter().map(|(port_label, _)| port_label.clone())),
    );
    test.comments = vec![
        "Each public port's evaluated attributes against its mirror's, and those of every rule".to_string(),
        "reached through their deps and default_deps (ports_mirror_test.bzl).".to_string(),
    ];
    test.load_from = Some(":ports_mirror_test.bzl".to_string());
    package.after.push(Statement::Rule(test));
    Ok(package)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::render_package;

    const FOO: &str = r##""""https://github.com/coreutils/gnulib/blob/abc/m4/foo.m4"""

load("@bazel_skylib//lib:selects.bzl", "selects")
load("//autoconf:autoconf_defaults.bzl", "autoconf_defaults")
load("//autoconf:autoconf_toolchain.bzl", autoconf = "autoconf_cache")
load("//autoconf:checks.bzl", "checks", "utils")
load("//gnulib:macros.bzl", "macros")

_PROLOGUE = [
    "#include <stdio.h>",
]

selects.config_setting_group(
    name = "_linux_x86_64",
    match_all = [
        "@platforms//os:linux",
        "@platforms//cpu:x86_64",
    ],
)

autoconf_defaults(
    name = "defaults",
    substs = {"HAVE_FOO": "1"},
    visibility = ["//visibility:private"],
)

# gl_FOO
autoconf(
    name = "foo",
    checks = [
        checks.AC_TRY_COMPILE(
            code = utils.AC_LANG_PROGRAM(_PROLOGUE, "return 0;"),
            define = "HAVE_FOO_WORKS",
        ),
    ] + select({
        ":_linux_x86_64": [checks.AC_DEFINE("FOO_X86", 1)],
        "//conditions:default": [],
    }) + macros.GL_CHECK_NEXT_HEADERS(["foo.h"]),
    default_deps = [":defaults"],
    visibility = ["//visibility:public"],
    deps = [
        "//autoconf/macros/AC_CHECK_INCLUDES_DEFAULT",
        "//gnulib/m4/bar",
    ] + select({
        "@platforms//os:windows": [],
        "//conditions:default": ["//gnulib/m4/bar:gl_BAR_EXTRA"],
    }),
)
"##;

    const BAR: &str = r##""""https://github.com/coreutils/gnulib/blob/abc/m4/bar.m4"""

load("//autoconf:autoconf_toolchain.bzl", autoconf = "autoconf_cache")
load("//autoconf:checks.bzl", "checks")

autoconf(
    name = "bar",
    checks = [checks.AC_CHECK_HEADER("bar.h")],
    visibility = ["//visibility:public"],
)

autoconf(
    name = "gl_BAR_EXTRA",
    checks = [checks.AC_DEFINE("BAR_EXTRA", 1)],
    visibility = ["//visibility:private"],
    deps = [":bar"],
)
"##;

    /// `pytest.raises(LiftError, match=...)`: the error's text contains `needle`.
    fn assert_lift_error<T: std::fmt::Debug>(result: Result<T, LiftError>, needle: &str) {
        match result {
            Err(LiftError(message)) => assert!(message.contains(needle), "{message:?} lacks {needle:?}"),
            Ok(value) => panic!("expected a LiftError matching {needle:?}, got {value:?}"),
        }
    }

    #[test]
    fn test_lift_reads_each_rule_as_text() {
        // Every rule, attribute by attribute, verbatim; the loads and constants it uses noted.
        let file = lift_file("gnulib/m4/foo", FOO).unwrap();
        assert_eq!(
            file.loads["autoconf"],
            (
                "//autoconf:autoconf_toolchain.bzl".to_string(),
                "autoconf_cache".to_string()
            )
        );
        assert_eq!(
            file.loads["macros"],
            ("//gnulib:macros.bzl".to_string(), "macros".to_string())
        );
        let constants: IndexMap<String, String> =
            IndexMap::from([("_PROLOGUE".to_string(), "[\n    \"#include <stdio.h>\",\n]".to_string())]);
        assert_eq!(file.constants, constants);
        let kinds: IndexMap<String, String> = file
            .rules
            .iter()
            .map(|rule| (rule.name.clone(), rule.kind.clone()))
            .collect();
        let expected: IndexMap<String, String> = IndexMap::from([
            ("_linux_x86_64".to_string(), "selects.config_setting_group".to_string()),
            ("defaults".to_string(), "autoconf_defaults".to_string()),
            ("foo".to_string(), "autoconf".to_string()),
        ]);
        assert_eq!(kinds, expected);
        let foo = file.rules.iter().find(|rule| rule.name == "foo").unwrap();
        assert!(foo.public);
        assert_eq!(foo.uses, ["_PROLOGUE", "checks", "macros", "utils"]);
        assert_eq!(foo.attrs["default_deps"], "[\":defaults\"]");
        assert!(foo.attrs["checks"].starts_with("[\n        checks.AC_TRY_COMPILE("));
        assert!(!foo.attrs.contains_key("visibility"));
    }

    #[test]
    fn test_lift_refuses_what_it_cannot_reproduce() {
        assert_lift_error(
            lift_file(
                "gnulib/m4/x",
                "load(\"//autoconf:autoconf_toolchain.bzl\", autoconf = \"autoconf_cache\")\nautoconf(name = NAME)\n",
            ),
            "computed name",
        );
        assert_lift_error(
            lift_file(
                "gnulib/m4/x",
                "load(\"//autoconf:autoconf_toolchain.bzl\", autoconf = \"autoconf_cache\")\nautoconf(\"x\")\n",
            ),
            "positional",
        );
        assert_lift_error(lift_file("gnulib/m4/x", "def f():\n    pass\n"), "does not carry");
        assert_lift_error(lift_file("gnulib/m4/x", "cc_library(name = \"x\")\n"), "does not carry");
    }

    #[test]
    fn test_mirror_declares_the_closure_in_the_package() {
        // From a project's dependency label: the port, the ports it reaches through plain deps and
        // select arms, its defaults and its config setting, each a rule of the package with the ports'
        // labels rewritten, the loads canonical, the constants qualified; `//autoconf/...` stays a
        // dependency.
        let ports = PortSnapshot::new([
            lift_file("gnulib/m4/foo", FOO).unwrap(),
            lift_file("gnulib/m4/bar", BAR).unwrap(),
        ]);
        let mirrored = mirror(&ports, ["@rules_cc_autoconf//gnulib/m4/foo"], "@rules_cc_autoconf", ":").unwrap();
        let mut labels: Vec<&String> = mirrored.labels.keys().collect();
        labels.sort();
        assert_eq!(
            labels,
            [
                "//gnulib/m4/bar:bar",
                "//gnulib/m4/bar:gl_BAR_EXTRA",
                "//gnulib/m4/foo:_linux_x86_64",
                "//gnulib/m4/foo:defaults",
                "//gnulib/m4/foo:foo",
            ]
        );
        assert_eq!(mirrored.labels["//gnulib/m4/foo:foo"], ":gnulib/m4/foo/foo");
        let mut package = Package::new("", "x");
        package
            .before
            .extend(mirrored.constants.into_iter().map(Statement::Assign));
        package.targets.extend(mirrored.targets);
        package.after.extend(mirrored.rules.into_iter().map(Statement::Rule));
        package.loads.extend(mirrored.loads);
        let text = render_package(&package, "@rules_cc_autoconf", false);
        assert!(text.contains("load(\"@rules_cc_autoconf//gnulib:macros.bzl\", gl_macros = \"macros\")"));
        assert!(text.contains("load(\"@rules_cc_autoconf//autoconf:checks.bzl\", \"checks\", \"utils\")"));
        assert!(text.contains("load(\"@bazel_skylib//lib:selects.bzl\", \"selects\")"));
        assert!(text.contains("_GNULIB_M4_FOO_PROLOGUE = ["));
        assert!(text.contains("code = utils.AC_LANG_PROGRAM(_GNULIB_M4_FOO_PROLOGUE, \"return 0;\")"));
        assert!(text.contains("\":gnulib/m4/foo/_linux_x86_64\": [checks.AC_DEFINE(\"FOO_X86\", 1)]"));
        assert!(text.contains("gl_macros.GL_CHECK_NEXT_HEADERS([\"foo.h\"])"));
        assert!(text.contains("\"//conditions:default\": [\":gnulib/m4/bar/gl_BAR_EXTRA\"]"));
        assert!(text.contains("\"@rules_cc_autoconf//autoconf/macros/AC_CHECK_INCLUDES_DEFAULT\""));
        assert!(text.contains("default_deps = [\":gnulib/m4/foo/defaults\"]"));
        assert!(text.contains("name = \"gnulib/m4/foo/defaults\""));
        assert!(text.contains("substs = {\"HAVE_FOO\": \"1\"}"));
        assert!(text.contains("name = \"gnulib/m4/foo/_linux_x86_64\""));
        assert!(text.contains("# @rules_cc_autoconf//gnulib/m4/foo:foo\nautoconf("));
        assert!(text.contains("visibility = [\"//visibility:private\"]"));
        assert!(!text.contains("# gl_FOO")); // a comment above the rule is the port file's, not the attribute's
        assert_lift_error(
            mirror(&ports, ["@rules_cc_autoconf//gnulib/m4/baz"], "@rules_cc_autoconf", ":"),
            "no such port rule",
        );
    }

    #[test]
    fn test_labels_are_told_from_text() {
        assert!(is_label(":x") && is_label("//gnulib/m4/foo") && is_label("@platforms//os:linux"));
        assert!(is_label("//conditions:default"));
        assert!(!is_label("@VAR@") && !is_label("// a comment") && !is_label("http://x"));
    }
}
