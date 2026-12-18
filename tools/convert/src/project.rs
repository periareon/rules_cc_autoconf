//! Project mode: one BUILD file (plus MODULE.bazel) for a whole configure.ac.
//!
//! The output follows the shape of the BCR overlays built on rules_cc_autoconf
//! (gzip, grep, cpio...): `autoconf_package_info` from AC_INIT, a `bool_flag` +
//! `config_setting` per configure option, one `autoconf` target for the
//! project's own checks with the gnulib modules it uses as deps, an
//! `autoconf_hdr` per AC_CONFIG_HEADERS entry, and, from lib/gnulib.mk, the
//! generated wrapper headers, the conditional ones, the conditional sources and
//! the library that compiles them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::automake::{Verdict, programs_tree, resolve_conditional};
use crate::common::{
    BOOL_OPTIONS, CONFIG_HEADERS, NO_WARNINGS, STANDARD_FEATURES_TODO, TOP_HEADERS, compatible_with, dict_literal,
    generated_docstring, headers_glob, inside_project, list_literal, module_name as common_module_name,
    no_warnings_statement, platform_exceptions, platform_labels, quote_label, standard_constant, standard_statement,
};
use crate::dataflow::Cond;
use crate::decisions::{self as dec, DecisionError, Decisions};
use crate::emit::{render_statement, render_target};
use crate::expand::Expansion;
use crate::gnulib_lib::{
    GNULIB_VARIABLE_RE, QUOTED_INCLUDE_RE, gnulib_library, gnulib_mk_paths, header_variables, literal_sed_substs,
    template_indicators, template_placeholders, template_variables,
};
use crate::gnulibmk;
use crate::index::PortIndex;
use crate::ir::{Assign, AttrValue, Call, Each, Package, Raw, Rule, Statement, Target, strings};
use crate::licenses;
use crate::lower;
use crate::makefiles::{
    configured_subdirs, literal_substs, option_switch, project_shape, subst_arms, subst_files, subst_values,
};
use crate::markers::Tree;
use crate::modulebazel::{ModuleBazelOptions, module_bazel, modules, source_tree_loads};
use crate::ownership;
use crate::ports::{LiftError, PortSnapshot, is_mirrored, mirror};
use crate::results::{
    SYSTEM_EXTENSION_DEFINES, all_provided_names, condition_providers, confdefs, drop_duplicate_defines,
    library_check_targets, merge_list_checks, merge_outer_substs, produced_results, registry_libraries_in_configure,
    rename_repeated_probes, sink_into_producing_arms, underscore_twins,
};
use crate::sources::{cross_package_includes, require_standards};
use crate::translate::{
    FlagInfo, Options, ProjectState, Translator, basename, condition_names, default_tarname, describe_in, iso_standard,
    provided_names, slug,
};

/// Automake conditionals gnulib spells with a macro the converter does not evaluate, and what the
/// hand-written overlays use for them: variable -> (configuration label -> value).
pub static KNOWN_SHELL_VARIABLES: LazyLock<IndexMap<&'static str, IndexMap<&'static str, i64>>> = LazyLock::new(|| {
    IndexMap::from([(
        "USES_MSVCRT",
        IndexMap::from([
            ("@rules_cc//cc/compiler:msvc-cl", 1),
            ("@rules_cc//cc/compiler:clang-cl", 1),
            (lower::DEFAULT_ARM, 0),
        ]),
    )])
});

/// What a project conversion fails with: a decisions-file error (the translator's, a decision of
/// the wrong shape), a file that cannot be read (Python's uncaught `OSError`), or a port BUILD
/// `--inline-checks` cannot reproduce.
#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    /// The decisions file is malformed or a decision has the wrong shape.
    #[error(transparent)]
    Decision(#[from] DecisionError),
    /// Reading a file of the source tree failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// A port BUILD the inline-checks lift cannot reproduce exactly.
    #[error(transparent)]
    Lift(#[from] LiftError),
}

/// What `convert_project` produces.
#[derive(Debug, Clone)]
pub struct ProjectResult {
    /// The root package: the BUILD file to write.
    pub package: Package,
    /// The MODULE.bazel text.
    pub module_bazel: String,
    /// The report lines.
    pub notes: Vec<String>,
    /// AC_INIT's package name (`GNU grep`).
    pub name: String,
    /// AC_INIT's version.
    pub version: String,
    /// AC_INIT's URL, or the www.gnu.org page of a GNU package.
    pub homepage: Option<String>,
    /// AC_CONFIG_SUBDIRS with a configure.ac of their own, the ones a `subdir:` decision rules out left out.
    pub subdirs: Vec<String>,
    /// Sub-configure -> how its package builds, for the ones configure enters conditionally (gawk's
    /// extension/ only where it finds dlfcn.h; see `subdir_gates`).
    pub subdir_gates: IndexMap<String, SubdirGate>,
    /// Why every target of this package is tagged `manual`, when it is one (`gate_package`).
    pub manual_package: Option<String>,
    /// AC_INIT's tarname: `flex`, where the name is "the fast lexical analyser generator".
    pub tarname: String,
    /// Written next to BUILD.bazel (autoheader's config.h.in).
    pub extra_files: IndexMap<String, String>,
    /// The options this package declares flags for; a sub-configure declaring one of them keys
    /// on this package's setting instead of a flag of its own (`ProjectState.shared_options`).
    pub option_names: Vec<String>,
    /// What the translation learned (templates, conditions): vendoring reads it.
    pub state: Option<ProjectState>,
    /// Repositories the BUILD files shipped in the source tree, or the hand-written BUILD.bazel, load.
    pub source_tree_modules: Vec<String>,
    /// Registry libraries the project links (tools/convert/libraries.py): module -> version.
    pub external_modules: IndexMap<String, String>,
    /// `module()` attributes kept from the MODULE.bazel that was at the destination.
    pub module_attrs: IndexMap<String, String>,
    /// Whether MODULE.bazel declares bazel_skylib (always: the test packages load it).
    pub uses_skylib: bool,
    /// The bison / flex modules whose rules run.
    pub tools: Vec<String>,
    /// The reproduce command of the banners.
    pub command: Option<String>,
}

impl ProjectResult {
    /// The registry module name: AC_INIT's tarname (else its name) as a module name.
    pub fn module_name(&self) -> String {
        common_module_name(if self.tarname.is_empty() {
            &self.name
        } else {
            &self.tarname
        })
    }
}

static LABEL_REPO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""@([A-Za-z][A-Za-z0-9_.-]*)(?://|")"#).expect("a valid pattern"));

static FILE_LIST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)AC_DEFUN\(\[gl_FILE_LIST\],\s*\[(.*?)\]\)").expect("a valid pattern"));

/// `define:<NAME>` decisions with a value: the config header's `#undef NAME` line rewritten to
/// `#define NAME <value>` (a select() of values: per arm, the other arms untouched), which the
/// resolver then leaves alone, so a port's result for the name does not reach the header.  A bare
/// name pins every config header of the project; `define:<package>:<NAME>` (`.` for the root) pins
/// the header of that package alone, where the labels its select() names live (gawk's pc/config.h
/// answers, selected on a setting its root BUILD.bazel defines).  Returns the `substitutions`
/// attribute value (a dict, or a `select()` of dicts) and notes.
pub fn pinned_defines(
    decisions: &mut Decisions,
    package_path: &str,
) -> Result<(Option<AttrValue>, Vec<String>), DecisionError> {
    let mut plain: IndexMap<String, String> = IndexMap::new();
    let mut arms: IndexMap<String, IndexMap<String, String>> = IndexMap::new();
    let mut notes: Vec<String> = Vec::new();
    let here = if package_path.is_empty() { "." } else { package_path };
    let keys: Vec<String> = decisions
        .items()
        .into_iter()
        .filter(|(key, raw)| key.starts_with("define:") && !matches!(raw, dec::DecisionValue::Word(_)))
        .map(|(key, _)| key.to_string())
        .collect();
    for key in keys {
        let rest = &key["define:".len()..];
        let (scope, scoped, name) = match rest.rsplit_once(':') {
            Some((scope, name)) => (scope, true, name),
            None => ("", false, rest),
        };
        if scoped && (if scope.is_empty() { "." } else { scope }) != here {
            continue;
        }
        let Some(decision) = decisions.optional(&key, "define")? else {
            continue;
        };
        let line = format!("#undef {name}");
        if let Some(value) = &decision.value {
            let value = scalar_text(value);
            plain.insert(line, format!("#define {name} {value}"));
            notes.push(format!("{name}: pinned to {value} in the config header ({key})"));
        } else {
            let values = decision.values.clone().unwrap_or_default();
            for (label, value) in &values {
                arms.entry(label.clone())
                    .or_default()
                    .insert(line.clone(), format!("#define {name} {}", scalar_text(value)));
            }
            let listed: Vec<String> = values
                .iter()
                .map(|(label, value)| format!("{label} {}", scalar_text(value)))
                .collect();
            notes.push(format!(
                "{name}: pinned per platform in the config header ({key}: {})",
                listed.join(", ")
            ));
        }
    }
    if plain.is_empty() && arms.is_empty() {
        return Ok((None, notes));
    }
    if arms.is_empty() {
        let dict: IndexMap<String, AttrValue> = plain.into_iter().map(|(k, v)| (k, AttrValue::Str(v))).collect();
        return Ok((Some(AttrValue::Dict(dict)), notes));
    }
    arms.entry(lower::DEFAULT_ARM.to_string()).or_default();
    let mut ordered: Vec<(&String, &IndexMap<String, String>)> = arms.iter().collect();
    ordered.sort_by_key(|(label, _)| label.as_str() == lower::DEFAULT_ARM);
    let rendered: Vec<String> = ordered
        .into_iter()
        .map(|(label, lines)| {
            let mut merged = plain.clone();
            for (k, v) in lines {
                merged.insert(k.clone(), v.clone());
            }
            format!("        \"{label}\": {}", dict_literal(&merged, "        "))
        })
        .collect();
    Ok((
        Some(AttrValue::Raw(Raw::new(format!(
            "select({{\n{},\n    }})",
            rendered.join(",\n")
        )))),
        notes,
    ))
}

/// Whether `name` is a split of the main target's body (`autoconf_1`, `autoconf_2`, ...).
pub fn is_split_body(name: &str, main: &str) -> bool {
    let prefix = format!("{main}_");
    name.strip_prefix(&prefix)
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

/// The m4 files gnulib-tool copied into the tree, by base name: gnulib-comp.m4's gl_FILE_LIST.
/// Their macros are gnulib's, whatever the snapshot named the file (bison's m4/printf-posix-rpl.m4,
/// since merged into printf-posix.m4, defines gl_FUNC_PRINTF_POSIX).
pub fn gnulib_file_list(sources: &IndexMap<String, String>) -> IndexSet<String> {
    let mut out: IndexSet<String> = IndexSet::new();
    for (relative, text) in sources {
        if basename(relative) != "gnulib-comp.m4" {
            continue;
        }
        for captures in FILE_LIST_RE.captures_iter(text) {
            for word in captures[1].split_whitespace() {
                if word.ends_with(".m4") {
                    out.insert(basename(word));
                }
            }
        }
    }
    out
}

/// The repositories the labels of a BUILD text name (`"@openssl//:crypto"`, `"@mbedtls"`):
/// the hand-written BUILD.bazel's dependencies, which the generated MODULE.bazel must declare.
pub fn label_repos(text: &str) -> IndexSet<String> {
    LABEL_REPO_RE
        .captures_iter(text)
        .map(|captures| captures[1].to_string())
        .collect()
}

/// The MODULE.bazel text; `version` overrides the package's (a registry entry's `1.2.bcr.3`),
/// `module_name` the declared name (the entry's directory, `libpcap` for the package `pcap`).
pub fn module_bazel_text(
    result: &ProjectResult,
    rules_version: &str,
    dev_override: Option<&str>,
    version: Option<&str>,
    module_name: Option<&str>,
) -> String {
    let name = [module_name, Some(&result.tarname), Some(&result.name)]
        .into_iter()
        .flatten()
        .find(|text| !text.is_empty())
        .unwrap_or("");
    let version = [version, Some(&result.version)]
        .into_iter()
        .flatten()
        .find(|text| !text.is_empty())
        .unwrap_or("");
    module_bazel(
        name,
        version,
        rules_version,
        dev_override,
        result.uses_skylib,
        &ModuleBazelOptions {
            tools: result.tools.clone(),
            command: result.command.clone(),
            source_modules: result.source_tree_modules.clone(),
            external_modules: result.external_modules.clone(),
            module_attrs: result.module_attrs.clone(),
        },
    )
}

/// A builder's spelling for "the module's own packages": normalized to the confinement.
pub const MODULE_PACKAGES: [&str; 1] = ["//:__subpackages__"];

/// How a sub-configure's package builds: under `compatible_with` (its targets'
/// `target_compatible_with`), or defined but tagged `manual` (`manual_reason` says why: the
/// `subdir:` decision is MANUAL, or still undecided).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SubdirGate {
    /// The `target_compatible_with` select() of the package's targets, when it builds somewhere only.
    pub compatible_with: Option<Raw>,
    /// Why the package's targets are tagged `manual`, when they are.
    pub manual_reason: Option<String>,
}

/// The sub-configures to convert and, for the ones configure enters only sometimes, the
/// `target_compatible_with` their packages' targets get.
///
/// configure enters gawk's extension/ only when `$enable_extensions` is yes, which its dlfcn.h
/// probe settles, and the Makefile.am lists the directory under `if ENABLE_EXTENSIONS`: a host
/// without dlfcn.h (MSVC) builds no extensions.  A target's existence cannot follow a probe, so
/// a `subdir:<dir>` decision says where the package builds: ALWAYS, NEVER (not converted),
/// MANUAL (defined, `tags = ["manual"]`) or the configuration labels (`!<label>,...` for
/// everywhere but those).  Without one, a condition that is purely about the host OS, or an
/// automake conditional that resolves to a constant or to one config_setting, is taken as it
/// stands; anything else asks for the decision, and the package's targets are `manual` until it
/// is made, as a program configure builds only when a probe holds is (`_program_build_attrs`).
pub fn subdir_gates(
    src: &Path,
    state: &mut ProjectState,
    decisions: &mut Decisions,
    subdirs: &[String],
    notes: &mut Vec<String>,
) -> Result<(Vec<String>, IndexMap<String, SubdirGate>), ProjectError> {
    let mut am_conditions: IndexMap<String, Vec<String>> = IndexMap::new();
    let makefile = src.join("Makefile.am");
    if makefile.is_file() {
        let mk = gnulibmk::parse(&read_text(&makefile)?);
        if let Some(words) = mk.conditional_variables.get("SUBDIRS") {
            for (word, am_cond) in words {
                am_conditions
                    .entry(word.trim_matches('/').to_string())
                    .or_default()
                    .push(am_cond.clone());
            }
        }
    }
    let mut kept: Vec<String> = Vec::new();
    let mut gates: IndexMap<String, SubdirGate> = IndexMap::new();
    for subdir in subdirs {
        let key = format!("subdir:{subdir}");
        let cond = state.subdir_conditions.get(subdir).cloned().unwrap_or(Cond::TRUE);
        let conditionals = am_conditions.get(subdir).cloned().unwrap_or_default();
        if let Some(decision) = decisions.optional(&key, "subdir")? {
            if decision.never() {
                notes.push(format!("{subdir}/: not converted ({key} is NEVER)"));
                continue;
            }
            kept.push(subdir.clone());
            if decision.manual() {
                gates.insert(
                    subdir.clone(),
                    SubdirGate {
                        compatible_with: None,
                        manual_reason: Some(format!("{key} is MANUAL")),
                    },
                );
                notes.push(format!(
                    "{subdir}/: its targets are defined but tagged manual ({key} is MANUAL)"
                ));
            } else if let Some(platforms) = decision.platforms.as_ref().filter(|p| !p.is_empty()) {
                gates.insert(
                    subdir.clone(),
                    SubdirGate {
                        compatible_with: Some(compatible_with(platforms, true)),
                        manual_reason: None,
                    },
                );
                notes.push(format!(
                    "{subdir}/: its targets build under {} only ({key})",
                    platforms.join(", ")
                ));
            }
            continue;
        }
        let mut gate: Option<Raw> = None;
        let mut reasons: Vec<String> = Vec::new();
        if cond != Cond::TRUE {
            let excluded = platform_exceptions(Some(&cond));
            let included = if excluded.is_none() {
                platform_labels(Some(&cond))
            } else {
                None
            };
            if let Some(excluded) = excluded.as_ref().filter(|labels| !labels.is_empty()) {
                gate = Some(compatible_with(excluded, false));
            } else if let Some(included) = included.as_ref().filter(|labels| !labels.is_empty()) {
                gate = Some(compatible_with(included, true));
            } else if excluded.is_none() && included.is_none() {
                reasons.push(format!(
                    "AC_CONFIG_SUBDIRS({subdir}) runs under `{}`",
                    describe_in(state, &cond)
                ));
            }
        }
        let mut never = false;
        for conditional in &conditionals {
            let (verdict, arm) = resolve_conditional(conditional, state, decisions)?;
            match verdict {
                Verdict::Never => {
                    notes.push(format!(
                        "{subdir}/: not converted (SUBDIRS lists it under `if {conditional}`, never true here)"
                    ));
                    never = true;
                    break;
                }
                Verdict::Holds => continue,
                Verdict::Unsettled(reason) => {
                    if let Some(arm) = arm {
                        if gate.is_none() {
                            gate = Some(compatible_with([arm], true));
                        }
                    } else {
                        reasons.push(format!("SUBDIRS lists it under `if {conditional}` ({reason})"));
                    }
                }
            }
        }
        if never {
            continue;
        }
        kept.push(subdir.clone());
        if !reasons.is_empty() {
            decisions.resolve(&dec::Request {
                key: key.clone(),
                kind: "subdir".to_string(),
                where_: "configure.ac".to_string(),
                summary: format!(
                    "configure enters {subdir}/ only sometimes, and a target's existence cannot depend on a \
                     probe result: say where its package builds"
                ),
                context: IndexMap::from([(
                    "condition".to_string(),
                    dec::ContextValue::List(reasons.iter().map(|r| dec::ContextValue::Str(r.clone())).collect()),
                )]),
            })?;
            let why = format!("{key} undecided: {}", reasons.join("; "));
            gates.insert(
                subdir.clone(),
                SubdirGate {
                    compatible_with: None,
                    manual_reason: Some(why.clone()),
                },
            );
            notes.push(format!(
                "{subdir}/: its targets are defined but tagged manual until {key} is decided ({why})"
            ));
        } else if let Some(gate) = gate {
            notes.push(format!(
                "{subdir}/: its targets build where configure enters it: {}",
                gate.text.replace('\n', " ")
            ));
            gates.insert(
                subdir.clone(),
                SubdirGate {
                    compatible_with: Some(gate),
                    manual_reason: None,
                },
            );
        }
    }
    Ok((kept, gates))
}

/// The C/C++ rule kinds a sub-configure's gate applies to.
pub const GATED_RULE_KINDS: [&str; 5] = ["cc_binary", "cc_import", "cc_library", "cc_shared_library", "cc_test"];

/// Apply a sub-configure's gate to every C/C++ rule of its package: `target_compatible_with`
/// where a rule has none of its own (the package builds where the parent configure enters the
/// directory), or `tags = ["manual"]` (defined, out of `//...`) for a MANUAL or undecided one.
pub fn gate_package(package: &mut Package, gate: &SubdirGate, notes: &mut Vec<String>) {
    let mut count = 0;
    for statement in &mut package.after {
        let Statement::Rule(rule) = statement else {
            continue;
        };
        if !GATED_RULE_KINDS.contains(&rule.kind.as_str()) {
            continue;
        }
        if gate.manual_reason.is_some() {
            let mut tags = strings(rule.attrs.get("tags")).expect("a rule's tags is a list");
            if !tags.iter().any(|tag| tag == "manual") {
                tags.push("manual".to_string());
                rule.attrs.insert("tags".to_string(), AttrValue::strings(tags));
                count += 1;
            }
        } else if let Some(compatible) = &gate.compatible_with
            && !rule.attrs.contains_key("target_compatible_with")
        {
            rule.attrs
                .insert("target_compatible_with".to_string(), AttrValue::Raw(compatible.clone()));
            count += 1;
        }
    }
    match &gate.manual_reason {
        Some(reason) => notes.push(format!("{count} target(s) tagged manual, out of `//...` ({reason})")),
        None => notes.push(format!(
            "{count} target(s) build where the parent configure enters this directory (its subdir: gate)"
        )),
    }
}

/// The visibility of what the conversion keeps to itself: private, or every package of the
/// converted tree when it has more than one (`shared`: a sub-configure, a hand-written `tests/`),
/// which is `//:__subpackages__` for a module and `//<dir>:__subpackages__` for a tree rendered
/// into a subdirectory of a larger workspace (`root_package`).
pub fn confined_visibility(root_package: &str, shared: bool) -> String {
    if shared {
        format!("//{root_package}:__subpackages__")
    } else {
        "//visibility:private".to_string()
    }
}

/// Every generated target gets an explicit visibility, so a `default_visibility` in the
/// hand-written BUILD.bazel never reaches them.  Public is what a builder marked so: what
/// `make install` ships (the libraries, programs and headers, under their aliases too), the
/// option flags, the module's configure options, and the `license` and `package_metadata`
/// targets, which consumers and SBOM rules name from outside the module as the registry's
/// hand-written entries let them.  The `autoconf` targets and every rule left
/// unmarked, or marked `//:__subpackages__` (the config headers, `autoconf_linkopts`, the option
/// settings, the gnulib and private header libraries, the generated-file rules,
/// `autoconf_package_info`), are `confined`.  A Raw statement (a `generated:` decision's rule) is
/// the author's as written.
pub fn confine_visibility(package: &mut Package, confined: &str) {
    for target in &mut package.targets {
        target.visibility = confined.to_string();
    }
    let module_packages = AttrValue::strings(MODULE_PACKAGES);
    for statement in package.before.iter_mut().chain(package.after.iter_mut()) {
        let attrs = match statement {
            Statement::Rule(rule) => &mut rule.attrs,
            Statement::Each(each) => &mut each.attrs,
            _ => continue,
        };
        if attrs.get("visibility").is_none_or(|value| *value == module_packages) {
            attrs.insert("visibility".to_string(), AttrValue::strings([confined]));
        }
    }
}

/// The keyword arguments of `convert_project`; `Default` is the Python defaults.
#[derive(Debug, Clone)]
pub struct ProjectOptions {
    /// The `local_path_override` path of rules_cc_autoconf under `--dev`.
    pub dev_override: Option<String>,
    /// The `bazel run` line that reproduces the conversion, for the banners.
    pub command: Option<String>,
    /// The whole source tree where `src` is a `--subdir` of it (the BUILD files shipped anywhere
    /// in the tree load into the generated module).
    pub source_root: Option<PathBuf>,
    /// The repositories the hand-written BUILD.bazel loads, declared the same way.
    pub extra_loads: IndexSet<String>,
    /// The hand-written BUILD.bazel's rules, name -> kind (a `generated:` decision may hand a file
    /// to one; an option flag steps aside for one).
    pub hand_targets: IndexMap<String, String>,
    /// The paths of the hand-written packages beside the root (an overlay's `tests/`), which no
    /// root rule may write into.
    pub hand_packages: IndexSet<String>,
    /// The hand-written BUILD.bazel's text (the option settings it keys a select() on are declared).
    pub hand_build: String,
    /// `module()` attributes kept from the MODULE.bazel that was at the destination.
    pub module_attrs: IndexMap<String, String>,
    /// The enclosing project's config headers library when `src` is an AC_CONFIG_SUBDIRS
    /// sub-configure (gawk's extension/ compiles with `-I$(srcdir)/..`).
    pub parent_headers: Option<String>,
    /// That package's path in the module (the scope of its `library:` decisions).
    pub package_path: String,
    /// The name MODULE.bazel declares when it is not AC_INIT's tarname (a registry entry's
    /// directory: `libpcap` for the package `pcap`).
    pub module_name: Option<String>,
    /// Module -> version for the registry modules the hand-written BUILD files' labels name
    /// (libssh2's `@openssl//:crypto`), declared beside the ones configure found.
    pub extra_modules: IndexMap<String, String>,
    /// Whether the module root gets a REPO.bazel with the repository's defaults (not for an
    /// http_archive's single BUILD file); on by default.
    pub repo_file: bool,
    /// The package the converted tree is rendered into, for the confinement visibility.
    pub root_package: String,
    /// The sub-configure's gate, when the parent configure enters it conditionally.
    pub gate: Option<SubdirGate>,
    /// The root package's options this sub-configure shares.
    pub shared_options: IndexSet<String>,
}

/// The Python defaults: everything empty or None, `repo_file` on.
impl Default for ProjectOptions {
    fn default() -> Self {
        Self {
            dev_override: None,
            command: None,
            source_root: None,
            extra_loads: IndexSet::new(),
            hand_targets: IndexMap::new(),
            hand_packages: IndexSet::new(),
            hand_build: String::new(),
            module_attrs: IndexMap::new(),
            parent_headers: None,
            package_path: String::new(),
            module_name: None,
            extra_modules: IndexMap::new(),
            repo_file: true,
            root_package: String::new(),
            gate: None,
            shared_options: IndexSet::new(),
        }
    }
}

/// Translate a whole project into a root package.  `options.command` is the
/// `bazel run` line that reproduces the conversion, for the banners; `source_root` the
/// whole source tree where `src` is a `--subdir` of it (the BUILD files shipped anywhere
/// in the tree load into the generated module); `extra_loads` the repositories the hand-written
/// BUILD.bazel loads, declared the same way, and `hand_targets` its rules, name -> kind (a
/// `generated:` decision may hand a file to one; an option flag steps aside for one), `hand_build` its text
/// (the option settings it keys a select() on are declared); `repo_file` whether the module root gets a
/// REPO.bazel with the repository's defaults (not for an http_archive's single BUILD file); `hand_packages`
/// the paths of the hand-written packages
/// beside the root (an overlay's `tests/`), which no root rule may write into; `parent_headers` the enclosing project's config headers
/// library when `src` is an AC_CONFIG_SUBDIRS sub-configure (gawk's extension/ compiles with
/// `-I$(srcdir)/..`) and `package_path` that package's path in the module (the scope of its
/// `library:` decisions); `module_name` the name MODULE.bazel declares when it is not AC_INIT's
/// tarname (a registry entry's directory: `libpcap` for the package `pcap`); `extra_modules`
/// module -> version for the registry modules the hand-written BUILD files' labels name (libssh2's
/// `@openssl//:crypto`), declared beside the ones configure found.  `decisions` is the caller's
/// table, read and asked through the whole conversion (a fresh one when None); `ports` the
/// checkout's ports for `--inline-checks`.
#[allow(clippy::too_many_arguments)]
pub fn convert_project(
    tree: Tree,
    expansion: &Expansion,
    src: &Path,
    index: Option<&PortIndex>,
    rules_version: &str,
    decisions: Option<&mut Decisions>,
    ports: Option<&PortSnapshot>,
    options: &ProjectOptions,
) -> Result<ProjectResult, ProjectError> {
    let mut local_decisions;
    let decisions: &mut Decisions = match decisions {
        Some(decisions) => decisions,
        None => {
            local_decisions = Decisions::default();
            &mut local_decisions
        }
    };
    let package_path = options.package_path.as_str();
    let scope = if package_path.is_empty() { "." } else { package_path };
    let configure_name = file_name(&expansion.configure_ac);
    let mut sources: IndexMap<String, String> = IndexMap::new();
    for relative in &expansion.m4_files {
        let path = expansion.work_dir.join(relative);
        if path.is_file() {
            sources.insert(relative.clone(), read_text(&path)?);
        }
    }
    sources.insert(configure_name.clone(), read_text(&expansion.configure_ac)?);

    let m4_files: Vec<String> = expansion.m4_files.iter().map(|f| basename(f)).collect();
    let ported: IndexSet<String> = m4_files
        .iter()
        .filter(|f| index.is_some_and(|index| index.file_port(f).is_some()))
        .cloned()
        .collect();
    let flatten: IndexSet<String> = m4_files.iter().filter(|f| *f == "gnulib-comp.m4").cloned().collect();
    // gnulib-tool's files stay selected (an unported macro of theirs is translated from its body);
    // a port target of a macro's name wins over the file (`Translator._gnulib_file`).
    let gnulib_files = gnulib_file_list(&sources);
    let mut selected: IndexSet<String> = m4_files
        .iter()
        .filter(|f| !ported.contains(*f) && !flatten.contains(*f))
        .cloned()
        .collect();
    selected.insert(configure_name.clone());

    let state = ProjectState {
        flatten_files: flatten,
        gnulib_files,
        port_ambiguous: index.map(PortIndex::ambiguous).unwrap_or_default(),
        port_substs: index.map(PortIndex::substs).unwrap_or_default(),
        port_plain_substs: index.map(PortIndex::plain_substs).unwrap_or_default(),
        port_result_substs: index.map(PortIndex::result_substs).unwrap_or_default(),
        port_probes: index.map(PortIndex::probes).unwrap_or_default(),
        port_variables: index.map(PortIndex::variables).unwrap_or_default(),
        port_conditionals: index.map(PortIndex::conditionals).unwrap_or_default(),
        package_path: scope.to_string(),
        hand_targets: options.hand_targets.clone(),
        hand_packages: options.hand_packages.clone(),
        hand_build: options.hand_build.clone(),
        shared_options: options.shared_options.clone(),
        ..Default::default()
    };
    let translator_options = Options {
        repo: "@rules_cc_autoconf".to_string(),
        in_repo: false,
        layout: "package".to_string(),
        ..Default::default()
    };
    let mut translator = Translator::new(
        tree,
        index.cloned(),
        &selected,
        &sources,
        translator_options,
        Some(state),
        Some(std::mem::take(decisions)),
    );
    let translated = translator
        .translate()
        .and_then(|_| translator.translate_root("autoconf", &configure_name));
    // The caller keeps its decisions (and the project state) as the Python shares the objects.
    *decisions = std::mem::take(&mut translator.decisions);
    let mut state = translator
        .project
        .take()
        .expect("the translator keeps the project state it was given");
    let mut main = translated?;
    let notes_libraries = registry_libraries_in_configure(&sources, &selected, &mut state, decisions, scope)?;
    // The root package, including the shared-probe helper targets the root
    // body created while it was translated.
    let mut package = match translator.packages.get_mut("") {
        Some(package) => std::mem::take(package),
        None => Package::new("", ""),
    };
    let empty: IndexSet<String> = package
        .targets
        .iter()
        .filter(|t| t.is_empty())
        .map(|t| t.name.clone())
        .collect();
    package.targets.retain(|t| !t.is_empty());
    let mut notes: Vec<String> = translator.report.notes.clone();
    notes.extend(notes_libraries);

    if !state.template_vars.is_empty() {
        // The value options' variables: the main target reads each string_flag as a
        // `build_settings` entry, so `@VAR@` substitutes in the generated files and `$(VAR)` is
        // a make variable for the Makefiles' `-DVAR` defines, whose targets list the main
        // target in `toolchains`.
        let mut vars: Vec<(&String, &String)> = state.template_vars.iter().collect();
        vars.sort();
        main.attrs.insert(
            "build_settings".to_string(),
            AttrValue::List(
                vars.into_iter()
                    .map(|(var, flag)| {
                        Call::new("checks.AC_BUILD_SETTING")
                            .kwarg("name", format!("ac_cv_subst_{var}"))
                            .kwarg("subst", var.as_str())
                            .kwarg("target", format!(":{flag}"))
                            .into()
                    })
                    .collect(),
            ),
        );
    }
    let gnulib_labels: Vec<String> = state.gnulib_packages.values().cloned().collect();
    notes.extend(drop_duplicate_defines(
        &mut main,
        &mut package.targets,
        index,
        &gnulib_labels,
        Some(decisions),
    )?);
    for target in package.targets.iter_mut().chain(std::iter::once(&mut main)) {
        notes.extend(rename_repeated_probes(target));
    }
    notes.extend(sink_into_producing_arms(&mut main));
    notes.extend(merge_outer_substs(&mut main));
    let header_labels: Vec<String> = state
        .gnulib_packages
        .values()
        .chain(state.gnulib_defaults.values())
        .cloned()
        .collect();
    notes.extend(header_variables(&mut main, &state, index, &header_labels));
    let port_defines = match index {
        Some(index) => {
            let labels: Vec<String> = main
                .deps
                .iter()
                .map(|d| d.label.clone())
                .chain(gnulib_labels.iter().cloned())
                .collect();
            index.reachable_defines(&labels).into_keys().collect()
        }
        None => IndexSet::new(),
    };
    let (segments, extensions) = confdefs(&mut main, &port_defines);
    if extensions {
        package.before.push(Statement::Assign(Assign {
            name: "SYSTEM_EXTENSIONS".to_string(),
            value: AttrValue::strings(SYSTEM_EXTENSION_DEFINES),
            comments: vec![
                "AC_USE_SYSTEM_EXTENSIONS: every probe configure runs afterwards sees these in".to_string(),
                "confdefs.h, so every compiling check lists them (the rules make that explicit).".to_string(),
            ],
        }));
    }
    // The segments stay in the package from here on, as the Python's shared objects do: the
    // slice `seg_start..seg_end` is them.
    let seg_start = package.targets.len();
    package.targets.extend(segments);
    let seg_end = package.targets.len();
    let init: Vec<String> = match &state.init_args {
        Some(args) if !args.is_empty() => args.clone(),
        _ => vec![String::new(), String::new()],
    };
    let project_name = {
        let trimmed = init[0].trim();
        if trimmed.is_empty() {
            file_name(src)
        } else {
            trimmed.to_string()
        }
    };
    let version = if init.len() > 1 {
        init[1].trim().to_string()
    } else {
        String::new()
    };
    // AC_INIT's default tarname is the lower-cased name without a `GNU ` prefix.
    let tarname = match init.get(3).map(|t| t.trim()) {
        Some(given) if !given.is_empty() => given.to_string(),
        _ => default_tarname(&project_name),
    };
    state.tarname = tarname.clone();
    let mut extra_modules: Vec<(&String, &String)> = options.extra_modules.iter().collect();
    extra_modules.sort();
    for (extra_name, extra_version) in extra_modules {
        if !state.external_modules.contains_key(extra_name) {
            state.external_modules.insert(extra_name.clone(), extra_version.clone());
            notes.push(format!(
                "@{extra_name}: named by a hand-written BUILD file's labels; bazel_dep added at {extra_version}"
            ));
        }
    }
    // A library pkg-config found carries the option it was found under (`pkg_conditions`); the
    // same library seen as a `-l` word in configure's text (grep's `-lpcre2-8` in m4/pcre.m4)
    // must not also join every target unconditionally.
    for (lib, label) in state.configure_libs.clone() {
        if state.pkg_cc_deps.contains(&label) && !state.pkg_in_libs.contains(&label) {
            state.configure_libs.shift_remove(&lib);
            notes.push(format!(
                "-l{lib}: the same registry library pkg-config found; linked where that result is used, \
                 not by every target"
            ));
        }
    }
    // The project is not a dependency of itself: readline's aclocal.m4 probes
    // -lreadline, which the library table resolves to the registry's readline.
    let own = state.module_name();
    if state.external_modules.shift_remove(&own).is_some() {
        notes.push(format!(
            "-l{own}: the project itself, not the registry module; dropped from MODULE.bazel and cc_deps"
        ));
    }
    let own_prefix = format!("@{own}//");
    state.configure_libs = state
        .configure_libs
        .iter()
        .filter(|(_, label)| !label.starts_with(&own_prefix))
        .map(|(lib, label)| (lib.clone(), label.clone()))
        .collect();
    let library_targets = library_check_targets(
        &mut main,
        &mut package.targets[seg_start..seg_end],
        &mut state,
        &mut notes,
    );
    package.targets.extend(library_targets);
    let merged = merge_list_checks(package.targets.iter_mut().chain(std::iter::once(&mut main)));
    if merged > 0 {
        notes.push(format!(
            "{merged} plural check call(s) merged into the first call of their macro with the same keywords"
        ));
    }
    for target in package.targets.iter_mut().chain(std::iter::once(&mut main)) {
        target.deps.retain(|d| !empty.contains(d.label.trim_start_matches(':')));
    }
    let sorted_empty: BTreeSet<&String> = empty.iter().collect();
    for name in sorted_empty {
        notes.push(format!(
            "{name}: an empty macro (no checks, no requirements); no target emitted"
        ));
    }

    package.docstring = generated_docstring(
        format!("{project_name} {version}").trim(),
        "targets",
        options.command.as_deref(),
    );

    // -- autoconf_package_info ------------------------------------------------
    // AC_INIT's defaults: GNU packages get their www.gnu.org page as the URL.
    let mut info_attrs: IndexMap<String, AttrValue> = IndexMap::from([
        ("package_name".to_string(), AttrValue::Str(project_name.clone())),
        ("module_bazel".to_string(), AttrValue::from("//:MODULE.bazel")),
        ("strip_bcr_version".to_string(), AttrValue::Bool(true)),
    ]);
    if let Some(bugreport) = init.get(2).map(|t| t.trim()).filter(|t| !t.is_empty()) {
        info_attrs.insert("package_bugreport".to_string(), AttrValue::from(bugreport));
    }
    if tarname != project_name {
        info_attrs.insert("package_tarname".to_string(), AttrValue::Str(tarname.clone()));
    }
    if let Some(url) = init.get(4).map(|t| t.trim()).filter(|t| !t.is_empty()) {
        info_attrs.insert("package_url".to_string(), AttrValue::from(url));
    } else if project_name.starts_with("GNU ") {
        info_attrs.insert(
            "package_url".to_string(),
            AttrValue::Str(format!("https://www.gnu.org/software/{tarname}/")),
        );
    }
    if state.automake {
        info_attrs.insert(
            "aliases".to_string(),
            AttrValue::Dict(IndexMap::from([
                ("PACKAGE".to_string(), AttrValue::from("PACKAGE_TARNAME")),
                ("VERSION".to_string(), AttrValue::from("PACKAGE_VERSION")),
            ])),
        );
    }
    let init_listed: Vec<String> = init.iter().map(|a| format!("[{}]", a.trim())).collect();
    package.before.push(Statement::Rule(Rule {
        kind: "autoconf_package_info".to_string(),
        name: "package".to_string(),
        attrs: info_attrs.clone(),
        comments: vec![format!(
            "configure.ac: AC_INIT({}); the version comes from MODULE.bazel so a `.bcr.N` bump has one place to edit.",
            init_listed.join(", ")
        )],
        load_from: Some("//autoconf:autoconf_package_info.bzl".to_string()),
        load_symbol: None,
    }));
    if !state.config_subdirs.is_empty() && package.path.is_empty() {
        // The sub-configures' packages (gawk's extension/) read the version from
        // the same MODULE.bazel.
        package
            .before
            .push(Statement::Raw(Raw::new("exports_files([\"MODULE.bazel\"])")));
    }

    let options_at = package.before.len(); // the configure options go here, once their use is known

    // -- the main autoconf target -------------------------------------------------
    let mut gnulib_deps: Vec<String> = state.gnulib_packages.values().cloned().collect();
    gnulib_deps.sort();
    if !gnulib_deps.is_empty() {
        package.before.push(Statement::Assign(Assign {
            name: "GNULIB_M4_DEPS".to_string(),
            value: AttrValue::strings(gnulib_deps),
            comments: vec![
                "Gnulib m4 modules the configure script uses (m4/gnulib-comp.m4 gl_INIT and the AC_REQUIREs \
                 reached from it), as the rules_cc_autoconf ports."
                    .to_string(),
            ],
        }));
        main.deps_suffix.push("GNULIB_M4_DEPS".to_string());
        // The split bodies (`autoconf_1`, ...) are parts of the same configure run: their checks
        // read the ports' results too (patch's GNULIB_UNISTD_H_GETOPT under REPLACE_GETOPT).
        for target in &mut package.targets {
            if is_split_body(&target.name, &main.name) && !target.deps_suffix.iter().any(|s| s == "GNULIB_M4_DEPS") {
                target.deps_suffix.push("GNULIB_M4_DEPS".to_string());
            }
        }
    }
    let mut gnulib_defaults: Vec<String> = state.gnulib_defaults.values().cloned().collect();
    gnulib_defaults.sort();
    if !gnulib_defaults.is_empty() {
        package.before.push(Statement::Assign(Assign {
            name: "GNULIB_M4_DEFAULT_DEPS".to_string(),
            value: AttrValue::strings(gnulib_defaults),
            comments: vec![
                "The gl_<HEADER>_H_DEFAULTS the configure script AC_REQUIREs: the headers' `:defaults`,".to_string(),
                "read beneath the results (a probe of the same name overrides a default).".to_string(),
            ],
        }));
        main.default_deps_suffix.push("GNULIB_M4_DEFAULT_DEPS".to_string());
    }
    let test_substs: IndexMap<String, String> = state
        .indicator_test_substs
        .iter()
        .filter(|(k, _)| !state.indicator_substs.contains(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !test_substs.is_empty() {
        let mut sorted: Vec<(&String, &String)> = test_substs.iter().collect();
        sorted.sort();
        package.before.push(Statement::Assign(Assign {
            name: "GNULIB_MODULE_INDICATOR_TEST_SUBSTS".to_string(),
            value: AttrValue::Dict(
                sorted
                    .into_iter()
                    .map(|(k, v)| (k.clone(), AttrValue::Str(v.clone())))
                    .collect(),
            ),
            comments: vec![
                "gl_<HEADER>_MODULE_INDICATOR calls in the tests' gl_INIT: the library's wrapper headers".to_string(),
                "read IN_<PACKAGE>_GNULIB_TESTS for these (0 in the library, 1 in the tests).".to_string(),
            ],
        }));
        main.checks.push(
            Raw::new(
                "[\n        checks.AC_SUBST(name, value)\n        for name, value in \
                 GNULIB_MODULE_INDICATOR_TEST_SUBSTS.items()\n    ]",
            )
            .into(),
        );
    }
    if !state.indicator_substs.is_empty() {
        let unique: BTreeSet<String> = state.indicator_substs.iter().cloned().collect();
        package.before.push(Statement::Assign(Assign {
            name: "GNULIB_MODULE_INDICATOR_SUBSTS".to_string(),
            value: AttrValue::strings(unique),
            comments: vec![
                "gl_<HEADER>_MODULE_INDICATOR calls in gl_INIT: the @GNULIB_*@ substitutions the".to_string(),
                ".in.h templates read; the rules_cc_autoconf <header>_h:defaults set them to 0.".to_string(),
            ],
        }));
        main.checks.push(
            Raw::new("[\n        checks.AC_SUBST(name, 1)\n        for name in GNULIB_MODULE_INDICATOR_SUBSTS\n    ]")
                .into(),
        );
    }
    let indicator_defines: BTreeSet<String> = state
        .indicator_defines
        .iter()
        .filter(|name| !state.indicator_test_defines.contains_key(*name))
        .cloned()
        .collect();
    // A later IN_<PKG>_GNULIB_TESTS definition overrides the library's 1.
    if !indicator_defines.is_empty() {
        package.before.push(Statement::Assign(Assign {
            name: "GNULIB_MODULE_INDICATOR_DEFINES".to_string(),
            value: AttrValue::strings(indicator_defines),
            comments: vec!["gl_MODULE_INDICATOR calls in gl_INIT: the config.h defines.".to_string()],
        }));
        main.checks.push(
            Raw::new(
                "[\n        checks.AC_DEFINE(name, 1)\n        for name in GNULIB_MODULE_INDICATOR_DEFINES\n    ]",
            )
            .into(),
        );
    }
    if !state.indicator_test_defines.is_empty() {
        let mut sorted: Vec<(&String, &dec::Scalar)> = state.indicator_test_defines.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));
        package.before.push(Statement::Assign(Assign {
            name: "GNULIB_MODULE_INDICATOR_TEST_DEFINES".to_string(),
            value: AttrValue::Dict(
                sorted
                    .into_iter()
                    .map(|(k, v)| (k.clone(), AttrValue::from(v.clone())))
                    .collect(),
            ),
            comments: vec![
                "gl_MODULE_INDICATOR_FOR_TESTS: modules the package uses only in its tests; the".to_string(),
                "IN_<PACKAGE>_GNULIB_TESTS value is 0 in the library and 1 in the tests.".to_string(),
            ],
        }));
        main.checks.push(
            Raw::new(
                "[\n        checks.AC_DEFINE(name, value)\n        for name, value in \
                 GNULIB_MODULE_INDICATOR_TEST_DEFINES.items()\n    ]",
            )
            .into(),
        );
    }
    main.add_dep(":package", None);
    main.comments.insert(
        0,
        "configure.ac: the project's own checks; the gnulib modules come through GNULIB_M4_DEPS.".to_string(),
    );
    package.targets.push(main);
    let main_idx = package.targets.len() - 1;

    // -- config headers -------------------------------------------------------------
    let (mut extra_files, config_targets) = config_header_rules(
        &mut package,
        &mut state,
        src,
        expansion,
        &mut notes,
        options.source_root.as_deref(),
        options.parent_headers.as_deref(),
        decisions,
    )?;

    // -- gnulib.mk ------------------------------------------------------------------
    let mk_paths = gnulib_mk_paths(src, expansion)?;
    if !mk_paths.is_empty() {
        for path in &mk_paths {
            gnulib_library(
                &mut package,
                path,
                src,
                &mut state,
                &config_targets,
                &mut notes,
                decisions,
            )?;
        }
        if mk_paths.len() > 1 {
            let listed: Vec<String> = state
                .gnulib_libraries
                .iter()
                .map(|lib| format!("{} ({})", lib.directory, lib.label))
                .collect();
            notes.push(format!(
                "gnulib libraries: {}; one set of results (gl_INIT) for all",
                listed.join(", ")
            ));
        }
        notes.extend(underscore_twins(&mut package, &mut state, index));
        notes.extend(condition_providers(&mut package, main_idx, &mut state, index));
        provide_unported_names(&mut package.targets[main_idx], &mut state, index, &mk_paths, &mut notes)?;
    } else {
        notes.push(
            "no lib/gnulib.mk found: no gnulib library; programs and libraries come from the Makefile.am \
             tree (or hand-written Makefile.in files)"
                .to_string(),
        );
    }

    // Over the earlier segments too: `_confdefs` moved the checks before the first
    // self-dependent probe into autoconf_1, bash's `AC_SUBST(LOCAL_DEFS, -DSHELL)` among them,
    // and the Makefiles' `$(LOCAL_DEFS)` must still resolve.
    let mut literal: IndexMap<String, String> = IndexMap::new();
    let mut values: IndexMap<String, Vec<String>> = IndexMap::new();
    let mut arms: IndexMap<String, IndexMap<String, String>> = IndexMap::new();
    for target in package.targets[seg_start..seg_end]
        .iter()
        .chain(std::iter::once(&package.targets[main_idx]))
    {
        literal.extend(literal_substs(target));
        values.extend(subst_values(target));
        arms.extend(subst_arms(target));
    }
    arms.retain(|name, _| !literal.contains_key(name));
    state.literal_substs = literal;
    state.subst_arms = arms;
    state.subst_values = values;
    state.subst_files = subst_files(&read_text(&expansion.expanded)?, src);
    state.produced_results = produced_results(&package, main_idx, &state, index);
    programs_tree(&mut package, src, decisions, &mut state, &mut notes)?;
    require_standards(&mut package.targets[main_idx], &mut state, &mut notes);
    let mut tool_kinds: BTreeSet<String> = BTreeSet::new();
    for statement in &package.after {
        if let Statement::Rule(rule) = statement
            && (rule.kind == "bison" || rule.kind == "flex")
        {
            tool_kinds.insert(rule.kind.clone());
        }
    }
    let option_statements = option_rules(&package, &mut state);
    package.before.splice(options_at..options_at, option_statements);
    notes.extend(option_errors(&mut package, &state));
    notes.extend(undeclared_options_note(&state));
    if package
        .after
        .iter()
        .any(|statement| matches!(statement, Statement::Rule(rule) if CC_RULES.contains(&rule.kind.as_str())))
    {
        package.before.push(Statement::Assign(no_warnings_statement()));
        notes.extend(module_flags(&mut package, decisions, scope)?);
    }
    if let Some(ports) = ports {
        notes.extend(inline_ports(&mut package, ports)?);
    }
    notes.extend(standard_decisions(&mut state, decisions, scope)?);
    standard_flags(&mut package, &state);
    notes.extend(probe_defines(&mut package, &state));
    let root = package_path.is_empty() || package_path == ".";
    let license_loads = license_rules(
        &mut package,
        src,
        decisions,
        package_path,
        &mut notes,
        options.repo_file && root,
    )?;

    // bazel_skylib is always declared: the module's own test packages (the
    // overlays' tests/) load diff_test and write_file from it, and
    // rules_cc_autoconf depends on it anyway.
    let uses_skylib = true;
    let mut loaded: IndexSet<String> = source_tree_loads(options.source_root.as_deref().unwrap_or(src));
    loaded.extend(options.extra_loads.iter().cloned());
    loaded.extend(license_loads.iter().cloned());
    // The overlay's own test module names the module (`m4_tool = "@m4//:m4"`): not a dependency.
    loaded.shift_remove(&state.module_name());
    loaded.shift_remove(options.module_name.as_deref().unwrap_or(""));
    let table = modules();
    let source_modules: Vec<String> = {
        let mut out: Vec<String> = loaded
            .iter()
            .filter(|r| table.get(*r).is_some_and(|m| m.role == "loaded"))
            .cloned()
            .collect();
        out.sort();
        out
    };
    let tools: Vec<String> = {
        let mut set: BTreeSet<String> = tool_kinds;
        set.extend(
            loaded
                .iter()
                .filter(|r| table.get(*r).is_some_and(|m| m.role == "tool"))
                .cloned(),
        );
        set.into_iter().collect()
    };
    let unknown: BTreeSet<&String> = loaded
        .iter()
        .filter(|r| !table.contains_key(*r) && !state.external_modules.contains_key(*r))
        .collect();
    for repo in unknown {
        notes.push(format!(
            "BUILD files in the source tree (or the hand-written BUILD.bazel) load @{repo}; no module is \
             known for it: add its bazel_dep to MODULE.bazel"
        ));
    }
    let module_bazel_text = module_bazel(
        options
            .module_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&state.tarname),
        &version,
        rules_version,
        options.dev_override.as_deref(),
        uses_skylib,
        &ModuleBazelOptions {
            tools: tools.clone(),
            command: options.command.clone(),
            source_modules: source_modules.clone(),
            external_modules: state.external_modules.clone(),
            module_attrs: options.module_attrs.clone(),
        },
    );
    let homepage: Option<String> = info_attrs
        .get("package_url")
        .and_then(AttrValue::as_str)
        .map(str::to_string);
    let mut subdirs: Vec<String> = Vec::new();
    for subdir in &state.config_subdirs {
        if ["configure.ac", "configure.in"]
            .iter()
            .any(|c| src.join(subdir).join(c).is_file())
        {
            subdirs.push(subdir.trim_matches('/').to_string());
        } else {
            notes.push(format!(
                "AC_CONFIG_SUBDIRS({subdir}): no configure.ac there; not followed"
            ));
        }
    }
    let known: IndexSet<String> = subdirs.iter().cloned().collect();
    for subdir in configured_subdirs(src, &known)? {
        notes.push(format!(
            "{subdir}/: has a configure.ac of its own and the Makefile.am's SUBDIRS is computed by \
             configure (texlive's $(MAKE_SUBDIRS)); converted as a package of this module"
        ));
        subdirs.push(subdir);
    }
    let (subdirs, gates) = subdir_gates(src, &mut state, decisions, &subdirs, &mut notes)?;
    if let Some(gate) = &options.gate {
        gate_package(&mut package, gate, &mut notes);
    }
    extra_files.extend(state.extra_templates.clone());
    if options.repo_file
        && root
        && let Some(repo_text) = repo_bazel(&state, !license_loads.is_empty())
    {
        extra_files.insert("REPO.bazel".to_string(), repo_text);
    }
    notes.insert(0, project_shape(src, &package)?);
    if root {
        root_includes(&mut package);
    }
    let shared = !options.hand_packages.is_empty() || !state.config_subdirs.is_empty() || !root;
    confine_visibility(&mut package, &confined_visibility(&options.root_package, shared));
    let external_modules = state.external_modules.clone();
    let option_names = state.option_names.clone();
    let tarname = state.tarname.clone();
    Ok(ProjectResult {
        package,
        module_bazel: module_bazel_text,
        notes,
        name: project_name,
        version,
        homepage,
        extra_files,
        state: Some(state),
        source_tree_modules: source_modules,
        external_modules,
        subdirs,
        subdir_gates: gates,
        option_names,
        manual_package: options.gate.as_ref().and_then(|gate| gate.manual_reason.clone()),
        tarname,
        module_attrs: options.module_attrs.clone(),
        uses_skylib,
        tools,
        command: options.command.clone(),
    })
}

static OPTION_VARIABLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:with|enable)_[a-z0-9_]+$").expect("a valid pattern"));

/// The names gnulib.mk and the wrapper-header templates read that no port and no check of the
/// project provides, given to the main target with the values the hand-written overlays use: the
/// literal sed substitutions of gnulib.mk, 0 for an indicator or a variable of a newer gnulib,
/// every conditional-dependencies switch enabled, a bool_flag for a ported macro's configure
/// option, 0 for any other template placeholder.
///
/// NOTE(port): the Python takes the package too and never reads it; the port leaves it out.
pub fn provide_unported_names(
    main: &mut Target,
    state: &mut ProjectState,
    index: Option<&PortIndex>,
    mk_paths: &[PathBuf],
    notes: &mut Vec<String>,
) -> io::Result<()> {
    let index_provided: IndexSet<String> = index.map(PortIndex::provided).unwrap_or_default();
    let mut provided = all_provided_names([&*main]);
    for path in mk_paths {
        let path_name = file_name(path);
        for (subst, value) in literal_sed_substs(&read_text(path)?) {
            if !provided.contains(&subst) {
                provided.insert(subst.clone());
                let mut call = Call::new("checks.AC_SUBST").arg(subst.as_str()).arg(value.as_str());
                call.comments = vec![format!(
                    "{path_name}: the wrapper headers' @{subst}@ is the literal `{value}` in the sed."
                )];
                main.checks.push(call.into());
            }
        }
    }
    // A template newer than a port's gnulib snapshot reads an indicator
    // no <header>_h default sets: 0, the module is not in this project.
    let mut known: IndexSet<String> = state.port_substs.clone();
    known.extend(state.indicator_substs.iter().cloned());
    known.extend(state.indicator_test_substs.keys().cloned());
    known.extend(provided.iter().cloned());
    let unknown_names: BTreeSet<String> = state
        .src_condition_exprs
        .values()
        .flat_map(|expr| condition_names(expr))
        .filter(|n| GNULIB_VARIABLE_RE.is_match(n))
        .filter(|n| !known.contains(n) && !index_provided.contains(n))
        .collect();
    for name in unknown_names {
        // bison's gnulib tests REPLACE_CALLOC; the ports' gnulib spells it
        // REPLACE_CALLOC_FOR_CALLOC_GNU: nothing provides the old name.
        let mut call = Call::new("checks.AC_SUBST").arg(name.as_str()).arg(0);
        call.comments = vec![format!(
            "{name} is tested by gnulib.mk but set by no rules_cc_autoconf port (a different gnulib); \
             0, as for an absent module."
        )];
        main.checks.push(call.into());
        notes.push(format!(
            "{name}: gnulib.mk condition over a variable no port provides; set to 0"
        ));
    }
    // Shell variables gnulib-comp.m4 computes outside any macro the ports
    // carry, and what the overlays provide for them: USES_MSVCRT is set by
    // an AC_EGREP_CPP for _MSC_VER inside `case $host_os in mingw*|windows*`
    // (the console-safe stdio module); the compiler says it directly.
    for (name, arms) in KNOWN_SHELL_VARIABLES.iter() {
        if known.contains(*name)
            || provided.contains(*name)
            || !state
                .src_condition_exprs
                .values()
                .any(|expr| condition_names(expr).iter().any(|n| n == name))
        {
            continue;
        }
        for (label, arm_value) in arms {
            let mut call = Call::new("checks.AC_SUBST").arg(*name).arg(*arm_value);
            if *label == lower::DEFAULT_ARM {
                call.comments = vec![format!(
                    "{name}: gnulib-comp.m4 sets it by an AC_EGREP_CPP for _MSC_VER on mingw*/windows*; \
                     the compiler says so directly."
                )];
            }
            main.arm(label, Some(name)).push(call.into());
        }
        notes.push(format!(
            "{name}: gnulib.mk condition over a shell variable gnulib-comp.m4 computes; provided per compiler"
        ));
    }
    // gnulib-tool --conditional-dependencies: gl_GNULIB_ENABLED_<module> says
    // whether another module pulled this one in, through shell functions
    // the converter does not run.  A static build enables them all.
    let mut enabled: BTreeSet<String> = state
        .src_condition_exprs
        .values()
        .flat_map(|expr| condition_names(expr))
        .filter(|n| n.starts_with("gl_GNULIB_ENABLED_"))
        .collect();
    enabled.extend(
        state
            .cond_headers
            .values()
            .filter(|cond| cond.starts_with("gl_GNULIB_ENABLED_"))
            .cloned(),
    );
    enabled.extend(
        state
            .header_conditions
            .values()
            .flat_map(|expr| condition_names(lower::expression(expr).expr.as_deref().unwrap_or("")))
            .filter(|n| n.starts_with("gl_GNULIB_ENABLED_")),
    );
    let defaults: BTreeSet<&String> = state
        .generate_defaults
        .iter()
        .filter(|n| {
            !known.contains(*n)
                && !provided.contains(*n)
                && !index_provided.contains(*n)
                && !state.header_conditions.contains_key(*n)
        })
        .collect();
    for name in defaults {
        let mut call = Call::new("checks.M4_VARIABLE").arg(name.as_str()).arg("false");
        call.comments = vec![format!(
            "{name}: a wrapper header's switch no port provides (an older gnulib's conditional); \
             the system header is used."
        )];
        main.checks.push(call.into());
        notes.push(format!(
            "{name}: conditional wrapper header switch no port provides; set to false"
        ));
    }
    let mut switches: BTreeSet<String> = enabled;
    switches.extend(state.enabled_switches.iter().cloned());
    for name in switches {
        if known.contains(&name) || provided.contains(&name) {
            continue;
        }
        let mut call = Call::new("checks.M4_VARIABLE").arg(name.as_str()).arg("true");
        call.comments = vec![format!(
            "{name}: a conditional-dependencies switch of gl_INIT; every module is enabled here."
        )];
        main.checks.push(call.into());
        notes.push(format!(
            "{name}: conditional-dependencies switch; set to true (the module is enabled)"
        ));
    }
    // Configure options declared by a ported m4 macro (gl_LIBSELINUX's
    // --with-selinux) that gl_INIT's gl_CONDITIONALs test: a bool_flag, off
    // by default as the registry overlays have it, exposed as the shell
    // variable the condition reads.
    let option_names: BTreeSet<String> = state
        .src_condition_exprs
        .values()
        .flat_map(|expr| condition_names(expr))
        .filter(|n| OPTION_VARIABLE_RE.is_match(n))
        .filter(|n| !known.contains(n) && !provided.contains(n))
        .collect();
    for name in option_names {
        let (kind, option) = name.split_once('_').unwrap_or((name.as_str(), ""));
        let (kind, option) = (kind.to_string(), option.to_string());
        if !state.flags.contains_key(&name) {
            state.flags.insert(
                name.clone(),
                FlagInfo {
                    macro_: if kind == "with" {
                        "AC_ARG_WITH".to_string()
                    } else {
                        "AC_ARG_ENABLE".to_string()
                    },
                    option: option.replace('_', "-"),
                    help: "declared by a ported m4 macro; off unless set".to_string(),
                    default: false,
                    build_default: None,
                    takes_value: false,
                    value_default: String::new(),
                },
            );
        }
        let label = state.label(&name, "yes");
        let mut call = Call::new("checks.AC_SUBST").arg(name.as_str()).arg(1);
        call.comments = vec![format!(
            "--{kind}-{}: gnulib.mk compiles sources under it; the option of a ported m4 macro.",
            option.replace('_', "-")
        )];
        main.arm(&label, Some(&name)).push(call.into());
        main.arm(lower::DEFAULT_ARM, Some(&name))
            .push(Call::new("checks.AC_SUBST").arg(name.as_str()).arg(0).into());
        notes.push(format!(
            "{name}: a configure option gnulib.mk tests, declared by a ported macro; a bool_flag \
             `{name}` (default False) provides it"
        ));
    }
    for indicator in template_indicators(&state.templates)? {
        if known.contains(&indicator) {
            continue;
        }
        let mut call = Call::new("checks.AC_SUBST").arg(indicator.as_str()).arg(0);
        call.comments = vec![format!(
            "@{indicator}@ is read by a template but set by no rules_cc_autoconf port (newer gnulib); \
             the module is not in this project."
        )];
        main.checks.push(call.into());
        notes.push(format!(
            "{indicator}: module indicator read by a template that no port provides; set to 0"
        ));
    }
    // A template newer than the ports' gnulib also reads HAVE_* / REPLACE_*
    // variables its <header>_h defaults would set before any probe
    // (HAVE_LANGINFO_T_FMT_AMPM): gnulib's defaults are 1 and 0, the
    // answer for a libc that has the function and needs no replacement.
    let mut all_known = known.clone();
    all_known.extend(index_provided.iter().cloned());
    for variable in template_variables(&state.templates)? {
        if all_known.contains(&variable) {
            continue;
        }
        let default_value: i64 = if variable.starts_with("HAVE_") { 1 } else { 0 };
        let mut call = Call::new("checks.AC_SUBST").arg(variable.as_str()).arg(default_value);
        call.comments = vec![format!(
            "@{variable}@ is read by a template but set by no rules_cc_autoconf port (newer gnulib); \
             gnulib's own default, {default_value}."
        )];
        main.checks.push(call.into());
        notes.push(format!(
            "{variable}: read by a template, set by no port (newer gnulib); gnulib's default {default_value}"
        ));
    }
    // Any other placeholder of a template that nothing provides: errno.in.h reads
    // @EMULTIHOP_HIDDEN@ / @EMULTIHOP_VALUE@ (gl_REPLACE_ERRNO_VALUE's results, which the
    // errno_h port does not carry) where the wrapper is generated at all (MSVC).  0, as the
    // hand-written overlays put there: an unsubstituted @NAME@ does not compile.
    let mut emitted: IndexSet<String> = IndexSet::new();
    for call in main.checks.iter().filter_map(|item| item.as_call()) {
        emitted.extend(provided_names(call));
    }
    for name in template_placeholders(&state.templates)? {
        if all_known.contains(&name) || emitted.contains(&name) {
            continue;
        }
        let mut call = Call::new("checks.AC_SUBST").arg(name.as_str()).arg(0);
        call.comments = vec![format!(
            "@{name}@ is read by a template but set by no rules_cc_autoconf port; 0."
        )];
        main.checks.push(call.into());
        notes.push(format!("{name}: read by a template, set by no port; set to 0"));
    }
    Ok(())
}

static MAKEFILE_OUT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|/)(GNUmakefile|Makefile)(\.in)?$").expect("a valid pattern"));

/// The config headers: AC_CONFIG_HEADERS as `autoconf_hdr` rules (autoheader's template when
/// configure.ac has none), AC_CONFIG_FILES headers rendered beside them, and the `config_headers`
/// library (with the sub-configures' `top_headers`); returns the extra files to write and the
/// header target names.
#[allow(clippy::too_many_arguments)]
pub fn config_header_rules(
    package: &mut Package,
    state: &mut ProjectState,
    src: &Path,
    expansion: &Expansion,
    notes: &mut Vec<String>,
    source_root: Option<&Path>,
    parent_headers: Option<&str>,
    decisions: &mut Decisions,
) -> Result<(IndexMap<String, String>, Vec<String>), ProjectError> {
    let mut extra_files: IndexMap<String, String> = IndexMap::new();
    if state.config_headers.is_empty()
        && let Some(autoheader_template) = &expansion.autoheader_template
        && autoheader_template.is_file()
    {
        let template_text = read_text(autoheader_template)?;
        if template_text.contains("#undef") && !src.join("config.h.in").exists() {
            extra_files.insert(
                "config.h.in".to_string(),
                ownership::marked(
                    &template_text,
                    ".in",
                    "autoheader's config.h.in for a configure.ac without AC_CONFIG_HEADERS",
                ),
            );
            state.config_headers.push("config.h".to_string());
            notes.push(
                "configure.ac has no AC_CONFIG_HEADERS (configure would pass the defines as -D flags): \
                 autoheader's config.h.in is written next to BUILD.bazel and rendered as config.h, \
                 which the sources see with HAVE_CONFIG_H (the BCR mpfr overlay does the same by hand)"
                    .to_string(),
            );
        }
    }
    let mut config_targets: Vec<String> = Vec::new();
    let (pinned, pinned_notes) = pinned_defines(decisions, &state.package_path)?;
    notes.extend(pinned_notes);
    // AC_CONFIG_HEADERS entry -> its template's text, where the template exists
    let mut template_texts: IndexMap<String, String> = IndexMap::new();
    for (index_, entry) in state.config_headers.iter().enumerate() {
        let (out, template) = split_entry(entry);
        let target_name = if index_ == 0 { "config".to_string() } else { slug(&out) };
        config_targets.push(target_name.clone());
        let mut attrs: IndexMap<String, AttrValue> = IndexMap::from([
            ("out".to_string(), AttrValue::Str(out.clone())),
            ("template".to_string(), AttrValue::Str(template.clone())),
            ("deps".to_string(), AttrValue::strings([":autoconf"])),
        ]);
        let mut comments = vec![format!("configure.ac: AC_CONFIG_HEADERS([{entry}]).")];
        let template_path = src.join(&template);
        if template_path.is_file() {
            template_texts.insert(entry.clone(), read_text(&template_path)?);
        }
        if let Some(pinned) = &pinned
            && template_texts.get(entry).is_some_and(|text| text.contains("#undef"))
        {
            attrs.insert("substitutions".to_string(), pinned.clone());
            comments.push(
                "`define:` decisions: lines pinned over the ports' results (a bundled gnulib older than \
                 the ports', whose sources want its own m4's answer)."
                    .to_string(),
            );
        }
        package.after.push(Statement::Rule(Rule {
            kind: "autoconf_hdr".to_string(),
            name: target_name,
            attrs,
            comments,
            load_from: Some("//autoconf:autoconf_hdr.bzl".to_string()),
            load_symbol: None,
        }));
    }
    state.config_targets = config_targets.clone();
    // `AC_CONFIG_FILES([config.h])`: a header configure renders from a hand-written template
    // (grub's config.h.in includes config-util.h and adds the installation directories).  Sources
    // include it as they do the AC_CONFIG_HEADERS output, so it joins config_headers.
    let mut subst_rules: Vec<Statement> = Vec::new();
    let mut subst_headers: Vec<String> = Vec::new();
    for entry in &state.config_files {
        let (out, template) = split_entry(entry);
        let (Some(out), Some(template)) = (inside_project(src, &out), inside_project(src, &template)) else {
            notes.push(format!(
                "AC_CONFIG_FILES([{entry}]): leaves the project directory; not generated"
            ));
            continue;
        };
        if MAKEFILE_OUT_RE.is_match(&out) || !src.join(&template).is_file() {
            notes.push(format!(
                "AC_CONFIG_FILES([{entry}]): not generated (an autoconf_hdr with mode = \"subst\" \
                 renders a template; Makefiles have no Bazel equivalent)"
            ));
            continue;
        }
        if let Some(inside) = state.hand_packages.iter().find(|p| out.starts_with(&format!("{p}/"))) {
            // cpio's tests/atlocal: Bazel rejects a root rule whose output lies in a subpackage.
            notes.push(format!(
                "AC_CONFIG_FILES([{entry}]): not generated; {inside}/ is a hand-written package, \
                 so the root package cannot write {out} (render it from {inside}/BUILD.bazel if it is needed)"
            ));
            continue;
        }
        // A file without a directory or an extension (gawk's `gawkbug`) would give the rule its
        // own output's name, which Bazel rejects.
        let rule_name = if slug(&out) != out {
            slug(&out)
        } else {
            format!("{}_file", slug(&out))
        };
        subst_rules.push(Statement::Rule(Rule {
            kind: "autoconf_hdr".to_string(),
            name: rule_name,
            attrs: IndexMap::from([
                ("out".to_string(), AttrValue::Str(out.clone())),
                ("mode".to_string(), AttrValue::from("subst")),
                ("template".to_string(), AttrValue::Str(template)),
                ("deps".to_string(), AttrValue::strings([":autoconf"])),
            ]),
            comments: vec![format!(
                "configure.ac: AC_CONFIG_FILES([{entry}]), the template with configure's values filled in."
            )],
            load_from: Some("//autoconf:autoconf_hdr.bzl".to_string()),
            load_symbol: None,
        }));
        if out.ends_with(".h") {
            subst_headers.push(out);
        }
    }
    state.subst_headers = subst_headers.clone();
    let mut header_targets = config_targets.clone();
    header_targets.extend(subst_headers.iter().map(|h| slug(h)));
    if !header_targets.is_empty() {
        // `AC_CONFIG_HEADERS([lib/config.h])`: sources still write `#include
        // <config.h>` (Makefile.am adds -Ilib), so that directory is an
        // include directory too.  In the root package `includes = ["."]` becomes the two
        // prefix attributes at the end (`_root_includes`).
        let dirs: Vec<String> = {
            let mut set: BTreeSet<String> = state
                .config_headers
                .iter()
                .map(|e| dirname(split_entry(e).0.as_str()))
                .collect();
            set.extend(subst_header_dirs(src, &subst_headers));
            set.remove("");
            set.into_iter().collect()
        };
        // make's src/config.h.in ends with `#include "../src/mkcustom.h"`: a file
        // every includer of config.h needs, declared here so the sandbox has it.
        let mut template_includes: Vec<String> = Vec::new();
        for (entry, text) in &template_texts {
            let (out, template) = match entry.split_once(':') {
                Some((out, template)) => (out.to_string(), template.to_string()),
                None => (entry.clone(), String::new()),
            };
            let base = dirname(if template.is_empty() { &out } else { &template });
            for captures in QUOTED_INCLUDE_RE.captures_iter(text) {
                let rel = normpath(&path_join(&base, &captures[1]));
                // Only what the `*.h` glob below does not already list (gawk's custom.h is
                // at the top level; make's src/mkcustom.h is not).
                if src.join(&rel).is_file()
                    && !rel.starts_with("..")
                    && rel.contains('/')
                    && !template_includes.contains(&rel)
                {
                    template_includes.push(rel);
                }
            }
        }
        // Not what the globs below list already (make's src/mkcustom.h, under the config header's directory).
        let plain: Vec<String> = template_includes
            .iter()
            .filter(|t| !dirs.contains(&dirname(t)))
            .map(|t| format!("\"{t}\""))
            .collect();
        // The config header's directory is an include directory of every dependent (make's
        // `includes = ["src"]`): its headers are declared with it, so a system header reaching
        // one through that path (MinGW's <unistd.h> includes <getopt.h>, found as src/getopt.h)
        // finds a declared file in the sandbox.
        let mut patterns = vec!["*.h".to_string()];
        patterns.extend(dirs.iter().map(|d| format!("{d}/*.h")));
        let glob_hdrs = headers_glob(&patterns, Vec::<String>::new(), "    ").text;
        // Files a sub-configure's sources read across the package boundary
        // (gawk's extension/time.c includes "../missing_d/strptime.c"): they
        // ride along with the top-level headers, which every package depends on.
        let crossing = cross_package_includes(src, source_root.unwrap_or(src));
        let mut includes = vec![".".to_string()];
        includes.extend(dirs.iter().cloned());
        let attrs: IndexMap<String, AttrValue> = if !state.config_subdirs.is_empty() && package.path.is_empty() {
            // A sub-configure generates its own config.h.  Bazel passes
            // `-iquote` for the repository root and its generated-files root
            // on every compile, so the root config.h would shadow it whenever
            // the root config headers are an input: the sub-configures depend
            // on the top-level headers alone.
            let listed = plain.join(", ");
            let hdrs = if listed.is_empty() {
                glob_hdrs.clone()
            } else {
                format!("[{listed}] + {glob_hdrs}")
            };
            let mut top_attrs: IndexMap<String, AttrValue> = IndexMap::from([
                ("hdrs".to_string(), AttrValue::Raw(Raw::new(hdrs))),
                ("includes".to_string(), AttrValue::strings(["."])),
            ]);
            if !crossing.is_empty() {
                top_attrs.insert("textual_hdrs".to_string(), AttrValue::strings(crossing.clone()));
            }
            top_attrs.insert("visibility".to_string(), AttrValue::strings(["//:__subpackages__"]));
            package.after.push(Statement::Rule(Rule {
                kind: "cc_library".to_string(),
                name: TOP_HEADERS.to_string(),
                attrs: top_attrs,
                comments: vec![
                    "The top-level headers without config.h: the sub-configures' packages generate \
                     their own, which a root config.h on the include path would shadow."
                        .to_string(),
                ],
                load_from: Some("@rules_cc//cc:cc_library.bzl".to_string()),
                load_symbol: None,
            }));
            IndexMap::from([
                (
                    "hdrs".to_string(),
                    AttrValue::strings(header_targets.iter().map(|t| format!(":{t}"))),
                ),
                ("includes".to_string(), AttrValue::strings(includes)),
                ("deps".to_string(), AttrValue::strings([format!(":{TOP_HEADERS}")])),
            ])
        } else {
            let mut items: Vec<String> = header_targets.iter().map(|t| quote_label(t)).collect();
            items.extend(plain.iter().cloned());
            let listed = items.join(", ");
            let mut attrs: IndexMap<String, AttrValue> = IndexMap::from([
                (
                    "hdrs".to_string(),
                    AttrValue::Raw(Raw::new(format!("[{listed}] + {glob_hdrs}"))),
                ),
                ("includes".to_string(), AttrValue::strings(includes)),
            ]);
            if !crossing.is_empty() {
                attrs.insert("textual_hdrs".to_string(), AttrValue::strings(crossing));
            }
            attrs
        };
        package.after.push(Statement::Rule(Rule {
            kind: "cc_library".to_string(),
            name: CONFIG_HEADERS.to_string(),
            attrs,
            comments: vec![
                "The config headers and the top-level headers, as `#include <config.h>` from any directory."
                    .to_string(),
            ],
            load_from: Some("@rules_cc//cc:cc_library.bzl".to_string()),
            load_symbol: None,
        }));
        state.header_libraries = vec![format!(":{CONFIG_HEADERS}")];
    }
    if let Some(parent_headers) = parent_headers.filter(|p| !p.is_empty())
        && !state.header_libraries.iter().any(|h| h == parent_headers)
    {
        state.header_libraries.push(parent_headers.to_string());
    }
    package.after.extend(subst_rules);
    Ok((extra_files, config_targets))
}

static INCLUDE_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^[ \t]*#[ \t]*include[ \t]*[<"]([^>"\n]+)[>"]"#).expect("valid regex"));
/// The files whose `#include` lines say how the tree spells a header.
const INCLUDING_SUFFIXES: [&str; 8] = [".c", ".h", ".cc", ".cpp", ".cxx", ".y", ".l", ".in"];

/// The include directories of the headers AC_CONFIG_FILES writes.
///
/// A header the sources include under a path (BIND's `lib/isc/include/isc/platform.h`, as
/// `<isc/platform.h>`) is found from the directory that spelling leaves (`lib/isc/include`), the
/// one the Makefiles' `-I` names.  Its own directory is not searched: `lib/isc/include/isc` also
/// holds BIND's `stdio.h` and `string.h`, which would then answer `#include <stdio.h>`.  A
/// header no source spells with a path keeps its own directory, as an AC_CONFIG_HEADERS output
/// does (`#include <config.h>` with `-Ilib`).
fn subst_header_dirs(src: &Path, subst_headers: &[String]) -> BTreeSet<String> {
    let nested: Vec<&String> = subst_headers.iter().filter(|h| h.contains('/')).collect();
    if nested.is_empty() {
        return BTreeSet::new();
    }
    fn walk(dir: &Path, spelled: &mut BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if !name.starts_with('.') {
                    walk(&path, spelled);
                }
            } else if INCLUDING_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
                && let Ok(bytes) = fs::read(&path)
            {
                let text = String::from_utf8_lossy(&bytes);
                spelled.extend(
                    INCLUDE_LINE_RE
                        .captures_iter(&text)
                        .map(|c| c[1].to_string())
                        .filter(|included| included.contains('/')),
                );
            }
        }
    }
    let mut spelled: BTreeSet<String> = BTreeSet::new();
    walk(src, &mut spelled);
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    for header in nested {
        let by_path: Vec<String> = spelled
            .iter()
            .filter(|included| !included.starts_with('.'))
            .filter_map(|included| header.strip_suffix(&format!("/{included}")).map(str::to_string))
            .collect();
        if by_path.is_empty() {
            dirs.insert(dirname(header));
        } else {
            dirs.extend(by_path);
        }
    }
    dirs
}

/// An AC_CONFIG_HEADERS / AC_CONFIG_FILES entry split at its `:`: the output and its template
/// (`<out>.in` when the entry names none).
fn split_entry(entry: &str) -> (String, String) {
    match entry.split_once(':') {
        Some((out, template)) if !template.is_empty() => (out.to_string(), template.to_string()),
        Some((out, _)) => (out.to_string(), format!("{out}.in")),
        None => (entry.to_string(), format!("{entry}.in")),
    }
}

/// The root package's `includes = ["."]` goes, and every root library with headers gets
/// `strip_include_prefix = "/"` with `include_prefix = "."`.  Together they reach a root header
/// the way `-I$(top_srcdir)` served it, on every Bazel a registry consumer runs:
///
/// - `includes = ["."]` would be the obvious spelling, but Bazel 7 and 8 refuse it at the main
///   repository's root, and everywhere it turns the repository root into a `-isystem` entry,
///   which gcc then drops from the quote chain it already holds through `-iquote`: a dependency's
///   `config.h` earlier in the bracket chain (gmp's, for mpfr's `#include "config.h"`) is found
///   first.
/// - `strip_include_prefix = "/"` gives Bazel 9 a virtual include directory with every header
///   under its repository path; Bazel 7 and 8 build that directory only for a header whose path
///   changes or, with an `include_prefix`, for a generated one, which `include_prefix = "."`
///   (a no-op on the path) provides: the generated `config.h` is reachable as `<config.h>`, and
///   the source headers of the root through `-iquote`, as before.
///
/// A library with a prefix of its own keeps it; a binary just loses the entry.  The virtual
/// directory of `config_headers` must come before a dependency that exposes a `config.h` of its
/// own (xz's), so the config headers library is first in `deps`.
pub fn root_includes(package: &mut Package) {
    for statement in &mut package.after {
        let Statement::Rule(rule) = statement else {
            continue;
        };
        if !CC_RULES.contains(&rule.kind.as_str()) {
            continue;
        }
        if let Some(AttrValue::List(items)) = rule.attrs.get("includes")
            && items.iter().any(|item| item.as_str() == Some("."))
        {
            let remaining: Vec<AttrValue> = items
                .iter()
                .filter(|item| item.as_str() != Some("."))
                .cloned()
                .collect();
            if !remaining.is_empty() {
                rule.attrs.insert("includes".to_string(), AttrValue::List(remaining));
            } else {
                rule.attrs.shift_remove("includes");
            }
        }
        if rule.kind == "cc_library"
            && rule.attrs.contains_key("hdrs")
            && !["strip_include_prefix", "include_prefix"]
                .iter()
                .any(|k| rule.attrs.contains_key(*k))
        {
            rule.attrs.insert("include_prefix".to_string(), AttrValue::from("."));
            rule.attrs
                .insert("strip_include_prefix".to_string(), AttrValue::from("/"));
        }
    }
}

static LICENSE_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(COPYING|LICEN[CS]E|COPYRIGHT)(\..*)?$").expect("a valid pattern"));

/// The rule kinds the module-wide flags and the standard pins apply to.
const CC_RULES: [&str; 3] = ["cc_library", "cc_binary", "cc_test"];
/// The module flag decisions, in order, and the constants they become.
const MODULE_FLAG_CONSTANTS: [(&str, &str); 3] =
    [("copts", "COPTS"), ("conlyopts", "CONLYOPTS"), ("cxxopts", "CXXOPTS")];

/// `MODULE_FLAG_CONSTANTS[kind]`.
fn module_flag_constant(kind: &str) -> &'static str {
    MODULE_FLAG_CONSTANTS
        .iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, constant)| *constant)
        .expect("a kind of MODULE_FLAG_CONSTANTS")
}

/// Compiler options every target of the package compiles with, from the never-requested
/// `copts:<package>`, `conlyopts:<package>` and `cxxopts:<package>` decisions (ppp's
/// `-Wno-error=incompatible-pointer-types`: a diagnostic clang 16 makes an error in code written
/// for older compilers, which no consumer can set on a module it depends on).  `COPTS` is
/// `NO_WARNINGS` plus the flags, and takes NO_WARNINGS' place in every target's `copts`;
/// `CONLYOPTS` / `CXXOPTS` become the attributes of the same name.
pub fn module_flags(
    package: &mut Package,
    decisions: &mut Decisions,
    package_path: &str,
) -> Result<Vec<String>, DecisionError> {
    let mut notes: Vec<String> = Vec::new();
    let mut flags: IndexMap<&'static str, Vec<String>> = IndexMap::new();
    for (kind, _) in MODULE_FLAG_CONSTANTS {
        let decision = decisions.optional(&format!("{kind}:{package_path}"), kind)?;
        flags.insert(kind, decision.and_then(|d| d.flags).unwrap_or_default());
    }
    if flags.values().all(|words| words.is_empty()) {
        return Ok(notes);
    }
    let mut constants: Vec<Statement> = Vec::new();
    for (kind, words) in &flags {
        if words.is_empty() {
            continue;
        }
        let name = module_flag_constant(kind);
        let value = if *kind == "copts" {
            AttrValue::Raw(Raw::new(
                format!("{NO_WARNINGS} + {}", py_repr_strings(words)).replace('\'', "\""),
            ))
        } else {
            AttrValue::strings(words.clone())
        };
        constants.push(Statement::Assign(Assign {
            name: name.to_string(),
            value,
            comments: vec![format!(
                "decisions.bzl: {kind}:{package_path}, for every target of the package."
            )],
        }));
        notes.push(format!(
            "{kind}:{package_path}: every target compiles with {}",
            words.join(" ")
        ));
        for word in words {
            if word.starts_with("-std=") || word.starts_with("/std:") {
                notes.push(format!(
                    "{kind}:{package_path} carries {word}, which the checks do not see: a language standard is a \
                     standard:{package_path}:<C|CXX> decision, pinned on every target and check alike"
                ));
            }
        }
    }
    let at = package
        .before
        .iter()
        .position(|st| matches!(st, Statement::Assign(a) if a.name == NO_WARNINGS))
        .expect("NO_WARNINGS is declared before the module flags")
        + 1;
    package.before.splice(at..at, constants);
    for statement in &mut package.after {
        let Statement::Rule(rule) = statement else {
            continue;
        };
        if !CC_RULES.contains(&rule.kind.as_str()) {
            continue;
        }
        if !flags["copts"].is_empty() {
            match rule.attrs.get("copts") {
                Some(AttrValue::Raw(copts)) if copts.text.starts_with(NO_WARNINGS) => {
                    let rest = copts.text[NO_WARNINGS.len()..].to_string();
                    rule.attrs
                        .insert("copts".to_string(), AttrValue::Raw(Raw::new(format!("COPTS{rest}"))));
                }
                None => {
                    rule.attrs
                        .insert("copts".to_string(), AttrValue::Raw(Raw::new("COPTS")));
                }
                _ => {}
            }
        }
        for kind in ["conlyopts", "cxxopts"] {
            if !flags[kind].is_empty() && !rule.attrs.contains_key(kind) {
                rule.attrs
                    .insert(kind.to_string(), AttrValue::Raw(Raw::new(module_flag_constant(kind))));
            }
        }
    }
    Ok(notes)
}

/// The attribute a language's standard pin lands in.
fn standard_attr(lang: &str) -> &'static str {
    match lang {
        "C" => "conlyopts",
        "CXX" => "cxxopts",
        other => panic!("a language of _STANDARD_ATTRS, not {other:?}"),
    }
}

/// The constants naming the gnulib ports `--inline-checks` mirrors.
const GNULIB_CONSTANTS: [&str; 2] = ["GNULIB_M4_DEPS", "GNULIB_M4_DEFAULT_DEPS"];

/// `--inline-checks`: the gnulib ports `GNULIB_M4_DEPS` and `GNULIB_M4_DEFAULT_DEPS` name,
/// and every port those reach, declared in the package (`ports.mirror`) in place of the
/// dependencies on `@rules_cc_autoconf//gnulib/...`, so their checks compile under the
/// package's own flags: a dependency's checks run in the dependency's configuration, which
/// knows nothing of the package's `C_STD_OPTS`, and gnulib's gl_C_BOOL then answers for the
/// toolchain's default mode while the package compiles in another.  `standard_flags` pins the
/// mirrors as it pins the package's own targets.  `//autoconf/...` ports stay dependencies.
pub fn inline_ports(package: &mut Package, ports: &PortSnapshot) -> Result<Vec<String>, LiftError> {
    let positions: Vec<usize> = package
        .before
        .iter()
        .enumerate()
        .filter(|(_, st)| matches!(st, Statement::Assign(a) if GNULIB_CONSTANTS.contains(&a.name.as_str())))
        .map(|(i, _)| i)
        .collect();
    if positions.is_empty() {
        return Ok(Vec::new());
    }
    let assign_labels = |statement: &Statement| -> Vec<String> {
        match statement {
            Statement::Assign(assign) => strings(Some(&assign.value)).expect("the gnulib constants are lists"),
            _ => Vec::new(),
        }
    };
    let roots: Vec<String> = positions
        .iter()
        .flat_map(|&i| assign_labels(&package.before[i]))
        .collect();
    let mirrored = mirror(ports, roots.iter().map(String::as_str), "@rules_cc_autoconf", ":")?;
    for &i in &positions {
        let labels: BTreeSet<String> = assign_labels(&package.before[i])
            .into_iter()
            .map(|label| {
                if is_mirrored(&label) {
                    mirrored.labels[&ports.resolve(&label)].clone()
                } else {
                    label
                }
            })
            .collect();
        let Statement::Assign(assign) = &mut package.before[i] else {
            continue;
        };
        assign.value = AttrValue::strings(labels);
        assign.comments.push(
            "--inline-checks: the ports are declared below, their checks compiled under this package's flags."
                .to_string(),
        );
    }
    let note = format!(
        "--inline-checks: {} gnulib port targets and {} defaults and settings are declared in the package in \
         place of the @rules_cc_autoconf//gnulib dependencies; their checks compile under the package's flags",
        mirrored.targets.len(),
        mirrored.rules.len()
    );
    let at = positions[0];
    package
        .before
        .splice(at..at, mirrored.constants.into_iter().map(Statement::Assign));
    package.targets.extend(mirrored.targets);
    package.after.extend(mirrored.rules.into_iter().map(Statement::Rule));
    package.loads.extend(mirrored.loads);
    Ok(vec![note])
}

/// The never-requested `standard:<package>:C` / `standard:<package>:CXX` decisions: the mode
/// every target and check of the package compiles in when the script pins none and the project
/// must (gawk's gnu11: its vendored regex makes implicit declarations clang >= 16 rejects in
/// strict ISO modes).  Taken as a macro's or a Makefile's pin is (`pinned_standards`, rendered
/// by `standard_flags` as `C_STD_OPTS` / `CXX_STD_OPTS` on the cc targets and the autoconf
/// targets alike), over whatever the script set: a `-std=` on the hand-written targets alone
/// would leave the checks in the toolchain's default mode, and the two disagree on gcc >= 15,
/// where C23 has `bool` built in and config.h then skips <stdbool.h>.
pub fn standard_decisions(
    state: &mut ProjectState,
    decisions: &mut Decisions,
    package_path: &str,
) -> Result<Vec<String>, DecisionError> {
    let mut notes: Vec<String> = Vec::new();
    for lang in ["C", "CXX"] {
        let key = format!("standard:{package_path}:{lang}");
        let Some(decision) = decisions.optional(&key, "standard")? else {
            continue;
        };
        let Some(dec::Scalar::Str(value)) = decision.value else {
            continue;
        };
        let previous = state.pinned_standards.get(lang).cloned();
        state.pinned_standards.insert(lang.to_string(), value.clone());
        state
            .standard_origins
            .insert(lang.to_string(), format!("decisions.bzl: {key}"));
        state.required_standards.insert(iso_standard(&value));
        let over = match &previous {
            Some(previous) if !previous.is_empty() && *previous != value => {
                format!(", over the {previous} the script set")
            }
            _ => String::new(),
        };
        notes.push(format!("{key}: every target and check compiles in {value} mode{over}"));
    }
    Ok(notes)
}

/// The standards configure switches the compiler into (`pinned_standards`), as `C_STD_OPTS` /
/// `CXX_STD_OPTS` constants on every cc target and autoconf target of the package: the
/// `conlyopts` / `cxxopts` the macro's or the flags' `-std=` amount to, per compiler family
/// (`common.standard_statement`).
pub fn standard_flags(package: &mut Package, state: &ProjectState) {
    let mut pins: Vec<(&String, &String)> = state.pinned_standards.iter().collect();
    pins.sort();
    for (lang, standard) in pins {
        let constant =
            standard_constant(lang).unwrap_or_else(|| panic!("a language of STANDARD_CONSTANTS, not {lang:?}"));
        let attr = standard_attr(lang);
        let at = package
            .before
            .iter()
            .position(|st| matches!(st, Statement::Assign(a) if a.name == NO_WARNINGS))
            .map(|i| i + 1)
            .unwrap_or(package.before.len());
        let origin = state
            .standard_origins
            .get(lang)
            .map(String::as_str)
            .unwrap_or("configure");
        package
            .before
            .insert(at, Statement::Assign(standard_statement(lang, standard, origin)));
        for statement in &mut package.after {
            if let Statement::Rule(rule) = statement
                && CC_RULES.contains(&rule.kind.as_str())
            {
                let value = plus_constant(rule.attrs.get(attr), constant);
                rule.attrs.insert(attr.to_string(), value);
            }
        }
        for target in &mut package.targets {
            if target.kind == "autoconf" {
                let value = plus_constant(target.attrs.get(attr), constant);
                target.attrs.insert(attr.to_string(), value);
            }
        }
    }
}

/// The `-D` / `-U` words configure appends to `CPPFLAGS` for good (`state.probe_defines`), as
/// `copts` of every autoconf target of the package: plain where the script appends them
/// everywhere, a select() over the host OS where a `case $host` does.  A word under any other
/// condition (an option, a probe) is left out and reported.  Returns the notes.
pub fn probe_defines(package: &mut Package, state: &ProjectState) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    let mut everywhere: Vec<String> = Vec::new();
    let mut arms: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (word, conds) in &state.probe_defines {
        let cond = lower::on_known_hosts(&crate::dataflow::disj(conds.iter().cloned()));
        if cond == Cond::TRUE {
            everywhere.push(word.clone());
        } else if cond == Cond::FALSE {
            continue;
        } else if let Some(os) = crate::common::pure_os_arms(Some(&cond)) {
            for (label, residual) in os {
                if residual == Cond::TRUE {
                    arms.entry(label).or_default().push(word.clone());
                }
            }
        } else {
            notes.push(format!(
                "CPPFLAGS: {word} is appended under a condition that is not the host OS; the checks compile without it"
            ));
        }
    }
    let mut expressions: Vec<String> = Vec::new();
    let list = |words: &[String]| {
        let quoted: Vec<String> = words.iter().map(|word| format!("\"{word}\"")).collect();
        format!("[{}]", quoted.join(", "))
    };
    if !everywhere.is_empty() {
        expressions.push(list(&everywhere));
        notes.push(format!(
            "CPPFLAGS: every check compiles with {} (appended by configure)",
            everywhere.join(" ")
        ));
    }
    if !arms.is_empty() {
        arms.entry(lower::DEFAULT_ARM.to_string()).or_default();
        let default = arms.remove(lower::DEFAULT_ARM).unwrap_or_default();
        let mut lines = vec!["select({".to_string()];
        for (label, words) in &arms {
            lines.push(format!("        \"{label}\": {},", list(words)));
            notes.push(format!(
                "CPPFLAGS: every check compiles with {} on {label} (appended by configure)",
                words.join(" ")
            ));
        }
        lines.push(format!("        \"{}\": {},", lower::DEFAULT_ARM, list(&default)));
        lines.push("    })".to_string());
        expressions.push(lines.join("\n"));
    }
    if expressions.is_empty() {
        return notes;
    }
    for target in &mut package.targets {
        if target.kind == "autoconf" {
            let (_, appended) = target
                .appended
                .entry("copts".to_string())
                .or_insert((false, Vec::new()));
            for expression in expressions.iter().rev() {
                if !appended.contains(expression) {
                    appended.insert(0, expression.clone());
                }
            }
        }
    }
    notes
}

/// `value + CONSTANT`: the constant alone for an absent or empty attribute.
pub fn plus_constant(value: Option<&AttrValue>, constant: &str) -> AttrValue {
    match value {
        None | Some(AttrValue::None) => AttrValue::Raw(Raw::new(constant)),
        Some(AttrValue::List(items)) if items.is_empty() => AttrValue::Raw(Raw::new(constant)),
        Some(AttrValue::Raw(raw)) => AttrValue::Raw(Raw::new(format!("{} + {constant}", raw.text))),
        Some(other) => AttrValue::Raw(Raw::new(format!(
            "{} + {constant}",
            py_repr_value(other).replace('\'', "\"")
        ))),
    }
}

/// REPO.bazel, the repository's defaults for every package of the module: the license metadata
/// (`default_package_metadata`, autoconf.bzl's `package_metadata`), and the language standard
/// configure switches the compiler into, written as the toolchain feature it will be and
/// commented out until rules_cc names the standards (`C_STD_OPTS` pins it meanwhile).  None when
/// there is nothing to set.
pub fn repo_bazel(state: &ProjectState, metadata: bool) -> Option<String> {
    let standards: Vec<&String> = ["C", "CXX"]
        .iter()
        .filter_map(|lang| state.pinned_standards.get(*lang))
        .collect();
    if !metadata && standards.is_empty() {
        return None;
    }
    let mut lines = vec![
        "# The repository's defaults: REPO.bazel applies to every package of the module.".to_string(),
        "repo(".to_string(),
    ];
    if metadata {
        lines.push("    # The license metadata every target carries (autoconf.bzl's package_metadata).".to_string());
        lines.push("    default_package_metadata = [\"//:package_metadata\"],".to_string());
    }
    if !standards.is_empty() {
        let features: Vec<String> = standards.iter().map(|s| format!("\"{s}\"")).collect();
        lines.push(format!("    # {STANDARD_FEATURES_TODO}"));
        lines.push(format!("    # features = [{}],", features.join(", ")));
    }
    lines.push(")".to_string());
    Some(ownership::marked(
        &(lines.join("\n") + "\n"),
        ".bazel",
        "REPO.bazel, the module's defaults",
    ))
}

/// The root package exports the license files the release ships (COPYING, LICENSE), as the
/// registry's hand-written entries do, and adds the registry's package metadata over them: a
/// `license()` per file with its SPDX identifier, the `package_metadata` that carries them with
/// the module's purl, and `package(default_package_metadata = ...)` so every target has them (REPO.bazel's
/// `repo(default_package_metadata = ...)` instead, for every package of the module, with `repo_defaults`).
/// Both are public, as the registry's hand-written entries make them: a consumer that ships the
/// notice file or lists the module's metadata names them from outside the module.
/// The identifier comes from a `license:<file>` decision, else from the text and the source
/// headers (`licenses.detect`); a file neither settles is requested, with its opening lines.
/// `IGNORE` leaves a file exported without metadata.  Returns the repositories the rules load,
/// for MODULE.bazel.
pub fn license_rules(
    package: &mut Package,
    src: &Path,
    decisions: &mut Decisions,
    package_path: &str,
    notes: &mut Vec<String>,
    repo_defaults: bool,
) -> Result<IndexSet<String>, ProjectError> {
    if !(package_path.is_empty() || package_path == ".") || !src.is_dir() {
        return Ok(IndexSet::new());
    }
    let mut files: Vec<String> = Vec::new();
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_file() && LICENSE_FILE_RE.is_match(&name) {
            files.push(name);
        }
    }
    files.sort();
    if files.is_empty() {
        return Ok(IndexSet::new());
    }
    let mut decided: IndexMap<String, String> = IndexMap::new();
    for file in &files {
        let key = format!("license:{file}");
        if let Some(decision) = decisions.optional(&key, "license")? {
            if let Some(spdx) = decision.spdx.filter(|s| !s.is_empty()) {
                decided.insert(file.clone(), spdx);
            }
            continue;
        }
        let (spdx, evidence) = licenses::detect(src, file)?;
        if let Some(spdx) = spdx.filter(|s| !s.is_empty()) {
            notes.push(format!(
                "license:{file}: {spdx} ({evidence}); a `license:` decision overrides"
            ));
            decided.insert(file.clone(), spdx);
            continue;
        }
        let text = read_text(&src.join(file))?;
        let head: Vec<String> = splitlines(&text).into_iter().take(12).map(str::to_string).collect();
        decisions.resolve(&dec::Request {
            key,
            kind: "license".to_string(),
            where_: file.clone(),
            summary: format!("{evidence}; the registry's package metadata needs its SPDX identifier"),
            context: IndexMap::from([(
                format!("{file}:1-{}", head.len()),
                dec::ContextValue::List(head.into_iter().map(dec::ContextValue::Str).collect()),
            )]),
        })?;
    }
    let mut statements: Vec<Statement> = Vec::new();
    if !decided.is_empty() && !repo_defaults {
        statements.push(Statement::Raw(Raw::new(
            "package(default_package_metadata = [\":package_metadata\"])",
        )));
    }
    let listed = if files.len() > 1 {
        list_literal(&files, "    ")
    } else {
        format!("[\"{}\"]", files[0])
    };
    statements.push(Statement::Raw(Raw::new(format!("exports_files({listed})"))));
    let mut names: Vec<String> = Vec::new();
    for (file, spdx) in &decided {
        // Named by the file, never the bare `license`: the registry's older hand-written overlays
        // declare a rules_license `license` of their own, which must not stand in for this one.
        let name = format!("license_{}", slug(file));
        names.push(name.clone());
        statements.push(Statement::Rule(Rule {
            kind: "license".to_string(),
            name,
            attrs: IndexMap::from([
                (
                    "kind".to_string(),
                    AttrValue::Str(format!("@package_metadata//licenses/spdx:{spdx}")),
                ),
                ("text".to_string(), AttrValue::Str(file.clone())),
                ("visibility".to_string(), AttrValue::strings(["//visibility:public"])),
            ]),
            comments: vec![format!("decisions.bzl: license:{file} is {spdx}.")],
            load_from: Some("@package_metadata//licenses/rules:license.bzl".to_string()),
            load_symbol: None,
        }));
    }
    if !decided.is_empty() {
        statements.push(Statement::Rule(Rule {
            kind: "package_metadata".to_string(),
            name: "package_metadata".to_string(),
            attrs: IndexMap::from([
                (
                    "attributes".to_string(),
                    AttrValue::strings(names.iter().map(|n| format!(":{n}"))),
                ),
                (
                    "purl".to_string(),
                    AttrValue::Raw(Raw::new(
                        "purl.bazel(\n        module_name(),\n        module_version(),\n    )",
                    )),
                ),
                ("visibility".to_string(), AttrValue::strings(["//visibility:public"])),
            ]),
            comments: Vec::new(),
            load_from: Some("@package_metadata//rules:package_metadata.bzl".to_string()),
            load_symbol: None,
        }));
        package
            .loads
            .push("load(\"@package_metadata//purl:purl.bzl\", \"purl\")".to_string());
    }
    package.before.splice(0..0, statements); // the first statements beneath the loads, where licensing goes
    Ok(if decided.is_empty() {
        IndexSet::new()
    } else {
        IndexSet::from(["package_metadata".to_string()])
    })
}

/// The errors only configure options decide (`Translator::option_abort`), once `option_rules`
/// settled which options are flags: the arms of a combination that names an option without a
/// flag go, and each error is noted either way.
pub fn option_errors(package: &mut Package, state: &ProjectState) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    for (family, message) in &state.error_messages {
        let kept: Vec<&IndexMap<String, bool>> = state
            .error_settings
            .iter()
            .filter(|(name, _)| {
                name.strip_prefix(family.as_str())
                    .is_some_and(|rest| rest.starts_with('_'))
            })
            .map(|(_, setting)| setting)
            .collect();
        if kept.is_empty() {
            notes.push(format!(
                "AC_MSG_ERROR({message}): decided by configure options alone, not all of them flags of the \
                 build; not modeled"
            ));
            continue;
        }
        let mut switches: Vec<String> = Vec::new();
        for name in kept.iter().flat_map(|setting| setting.keys()) {
            let switch = option_switch(state, name);
            if !switches.contains(&switch) {
                switches.push(switch);
            }
        }
        notes.push(format!(
            "AC_MSG_ERROR({message}): decided by {} alone; the build fails with the message in the same \
             combinations",
            switches.join(", ")
        ));
    }
    for target in &mut package.targets {
        target.selects.retain(|family, arms| {
            let Some(name) = family.strip_prefix(':') else {
                return true;
            };
            if !state.error_messages.contains_key(name) {
                return true;
            }
            arms.retain(|label, _| label == crate::ir::DEFAULT_ARM || state.error_settings.contains_key(&label[1..]));
            arms.len() > 1
        });
    }
    notes
}

/// The options `option_rules` declared no flag for, with how to get one: nothing in the output
/// keys on them (BIND's `--enable-threads` and `--with-openssl`, decided in `case` blocks the
/// conditions do not follow), so a decision that wants one has to name its setting.
pub fn undeclared_options_note(state: &ProjectState) -> Option<String> {
    let mut missing: Vec<(String, String)> = state
        .flags
        .keys()
        .filter(|name| !state.option_names.contains(*name) && !state.shared_options.contains(*name))
        .map(|name| (option_switch(state, name), format!(":{name}_enabled")))
        .collect();
    if missing.is_empty() {
        return None;
    }
    missing.sort();
    let listed: Vec<String> = missing
        .iter()
        .map(|(switch, setting)| format!("{switch} (`{setting}`)"))
        .collect();
    Some(format!(
        "options without a flag (no select() in the output keys on them): {}. A decision or the hand-written \
         BUILD.bazel that names an option's setting in a select() declares its flag",
        listed.join(", ")
    ))
}

/// The build-setting rule kinds a hand-written flag of an option's name may be.
pub const FLAG_KINDS: [&str; 3] = ["bool_flag", "string_flag", "int_flag"];

static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-?[0-9]+$").expect("a valid pattern"));

/// The configure options as build settings: only the ones some `select()`
/// in the output keys on, each with the config_settings it uses.  An option
/// only ever compared with yes / no is a `bool_flag`; one the script compares
/// with other values is a `string_flag` (an `int_flag` when they are all
/// numbers) with one config_setting per value.
pub fn option_rules(package: &Package, state: &mut ProjectState) -> Vec<Statement> {
    let mut rendered: Vec<String> = package.before.iter().map(render_statement).collect();
    rendered.extend(package.targets.iter().map(render_target));
    rendered.extend(package.after.iter().map(render_statement));
    let body = rendered.join("\n");
    let mut by_option: IndexMap<String, BTreeSet<String>> = IndexMap::new();
    for (label, (name, value)) in &state.option_settings {
        if body.contains(&format!("\"{label}\"")) && state.flags.contains_key(name) {
            by_option.entry(name.clone()).or_default().insert(value.clone());
        }
    }
    // A decision or the hand-written BUILD.bazel may key a select() on an option's
    // `:<name>_enabled` setting that no translated condition reached (gawk's `extensions`, whose
    // tests mix in the host OS; libssh2's `libz`, whose only test every invocation answers alike):
    // the option is a flag then too.
    for name in state.flags.keys() {
        let setting = format!("\":{name}_enabled\"");
        if body.contains(&setting) || state.hand_build.contains(&setting) {
            by_option.entry(name.clone()).or_default().insert("yes".to_string());
        }
    }
    // A value option (`--with-runtime-dir=DIR`) is a flag whether or not a select() keys on it:
    // its value feeds the template variables.
    for (name, info) in &state.flags {
        if info.takes_value {
            by_option.entry(name.clone()).or_default();
        }
    }
    // An option a sub-configure shares with the root is the root's flag (`shared_options`): the
    // sub-package keys on `//:<name>_enabled` and declares nothing of its own.
    for name in &state.shared_options {
        by_option.shift_remove(name);
    }
    // A combination configure refuses (`error_settings`) is one of flags the build has: an
    // option nothing else keys on gets no flag for the error alone, there being no way to ask
    // for the combination (`option_errors` drops its arm).
    state
        .error_settings
        .retain(|_, setting| setting.keys().all(|name| by_option.contains_key(name)));
    let mut option_names: Vec<String> = by_option.keys().cloned().collect();
    option_names.sort();
    state.option_names = option_names.clone();
    let mut rules: Vec<Statement> = Vec::new();
    let mut taken: IndexSet<String> = package.targets.iter().map(|t| t.name.clone()).collect();
    for statement in &package.after {
        match statement {
            Statement::Target(target) => taken.insert(target.name.clone()),
            Statement::Rule(rule) => taken.insert(rule.name.clone()),
            Statement::Assign(assign) => taken.insert(assign.name.clone()),
            Statement::Raw(_) | Statement::Each(_) => false,
        };
    }
    // The yes/no options, as one table with a `bool_flag` and a `config_setting` comprehension
    // over it (thirteen lines an option otherwise).  An option whose flag had to step aside, or
    // whose flag or setting BUILD.bazel replaces (the replacement goes by a rule's literal
    // name, which a comprehension has none of), is written out on its own.
    let mut table: IndexMap<String, bool> = IndexMap::new();
    let mut table_comments: Vec<String> = Vec::new();
    for name in &option_names {
        let flag = &state.flags[name];
        let hand_named =
            state.hand_targets.contains_key(name) || state.hand_targets.contains_key(&format!("{name}_enabled"));
        if by_option[name].iter().all(|v| v == "yes") && !flag.takes_value && !taken.contains(name) && !hand_named {
            table.insert(name.clone(), flag.generated_default());
            table_comments.push(
                format!(
                    "{name}: configure.ac: {}([{}]): {}",
                    flag.macro_, flag.option, flag.help
                )
                .trim_end_matches([':', ' '])
                .to_string(),
            );
        }
    }
    if table.len() < 2 {
        table.clear();
    }
    if !table.is_empty() {
        rules.push(Statement::Assign(Assign {
            name: BOOL_OPTIONS.to_string(),
            value: AttrValue::Dict(
                table
                    .iter()
                    .map(|(name, default)| (name.clone(), AttrValue::Bool(*default)))
                    .collect(),
            ),
            comments: table_comments,
        }));
        rules.push(Statement::Each(Each {
            kind: "bool_flag".to_string(),
            attrs: IndexMap::from([
                ("name".to_string(), AttrValue::Raw(Raw::new("name"))),
                ("build_setting_default".to_string(), AttrValue::Raw(Raw::new("default"))),
                ("visibility".to_string(), AttrValue::strings(["//visibility:public"])),
            ]),
            over: format!("name, default in {BOOL_OPTIONS}.items()"),
            comments: Vec::new(),
            load_from: Some("@bazel_skylib//rules:common_settings.bzl".to_string()),
            load_symbol: None,
        }));
        rules.push(Statement::Each(Each {
            kind: "config_setting".to_string(),
            attrs: IndexMap::from([
                ("name".to_string(), AttrValue::Raw(Raw::new("name + \"_enabled\""))),
                (
                    "flag_values".to_string(),
                    AttrValue::Raw(Raw::new("{\":\" + name: \"True\"}")),
                ),
            ]),
            over: format!("name in {BOOL_OPTIONS}"),
            comments: Vec::new(),
            load_from: None,
            load_symbol: None,
        }));
    }
    let setting_rule = |name: &str, flag_name: &str, value: &str| -> Statement {
        let setting = if value == "yes" {
            format!("{name}_enabled")
        } else {
            format!("{name}_{}", slug(value))
        };
        Statement::Rule(Rule {
            kind: "config_setting".to_string(),
            name: setting,
            attrs: IndexMap::from([(
                "flag_values".to_string(),
                AttrValue::Dict(IndexMap::from([(format!(":{flag_name}"), AttrValue::from(value))])),
            )]),
            comments: Vec::new(),
            load_from: None,
            load_symbol: None,
        })
    };
    let flag_rule = |kind: &str, flag_name: &str, attrs: IndexMap<String, AttrValue>, comment: String| -> Statement {
        Statement::Rule(Rule {
            kind: kind.to_string(),
            name: flag_name.to_string(),
            attrs,
            comments: vec![comment],
            load_from: Some("@bazel_skylib//rules:common_settings.bzl".to_string()),
            load_symbol: None,
        })
    };
    let public = || AttrValue::strings(["//visibility:public"]);
    for name in &option_names {
        if table.contains_key(name) {
            continue;
        }
        let flag = state.flags[name].clone();
        let values = &by_option[name];
        let comment = format!("configure.ac: {}([{}]): {}", flag.macro_, flag.option, flag.help)
            .trim_end_matches([':', ' '])
            .to_string();
        let switch = if flag.macro_ == "AC_ARG_ENABLE" {
            "enable"
        } else {
            "with"
        };
        // An option named like a target: a generated library of that name (--with-foo next to
        // `libfoo.a`), or a hand-written rule of that name that is not a flag (an alias kept
        // for an archive's old label).  The flag steps aside to `<name>_option`; the
        // config_settings (what the selects key on) keep their names.  Under the target's name
        // the flag would be left out as replaced, and the config_setting would read a library
        // as a flag.  A flag BUILD.bazel declares itself replaces the generated one, as any
        // hand-written rule does.
        let hand_kind = state.hand_targets.get(name);
        let flag_name = if taken.contains(name) || hand_kind.is_some_and(|kind| !FLAG_KINDS.contains(&kind.as_str())) {
            format!("{name}_option")
        } else {
            name.clone()
        };
        if flag.takes_value {
            // `--with-x=VALUE`, the value copied into a substituted variable: a string_flag with
            // configure's default (the main target reads it as a build setting); its config_settings, when
            // the script also compares the value, follow.
            rules.push(flag_rule(
                "string_flag",
                &flag_name,
                IndexMap::from([
                    (
                        "build_setting_default".to_string(),
                        AttrValue::Str(flag.value_default.clone()),
                    ),
                    ("visibility".to_string(), public()),
                ]),
                format!("{comment} (--{switch}-{}=VALUE)", flag.option),
            ));
            for value in values {
                rules.push(setting_rule(name, &flag_name, value));
            }
            continue;
        }
        if values.iter().all(|v| v == "yes") {
            rules.push(flag_rule(
                "bool_flag",
                &flag_name,
                IndexMap::from([
                    (
                        "build_setting_default".to_string(),
                        AttrValue::Bool(flag.generated_default()),
                    ),
                    ("visibility".to_string(), public()),
                ]),
                comment,
            ));
            rules.push(Statement::Rule(Rule {
                kind: "config_setting".to_string(),
                name: format!("{name}_enabled"),
                attrs: IndexMap::from([(
                    "flag_values".to_string(),
                    AttrValue::Dict(IndexMap::from([(format!(":{flag_name}"), AttrValue::from("True"))])),
                )]),
                comments: Vec::new(),
                load_from: None,
                load_symbol: None,
            }));
            continue;
        }
        // The word the not-given action assigns names a state only when something compares the
        // option against it (BIND's `--with-openssl` and `auto`).  Otherwise (`with_eddsa="auto"`,
        // then `case "$with_eddsa" in yes|all) ... no) ... *)`) no setting matches the word, and the
        // flag would start in the default arm, which reads as `--without-x`: the state the option
        // not given is in is `yes` for an option on by default, `no` for the others.
        let default = match state.flag_defaults.get(name) {
            Some(default)
                if !default.is_empty() && (values.contains(default) || default == "yes" || default == "no") =>
            {
                default.clone()
            }
            _ => {
                if flag.generated_default() {
                    "yes".to_string()
                } else {
                    "no".to_string()
                }
            }
        };
        let mut allowed: BTreeSet<String> = values.clone();
        allowed.insert(default.clone());
        allowed.insert("yes".to_string());
        allowed.insert("no".to_string());
        if values
            .iter()
            .chain(std::iter::once(&default))
            .all(|v| NUMBER_RE.is_match(v))
        {
            rules.push(flag_rule(
                "int_flag",
                &flag_name,
                IndexMap::from([
                    (
                        "build_setting_default".to_string(),
                        AttrValue::Int(default.parse::<i64>().expect("a number the pattern matched")),
                    ),
                    ("visibility".to_string(), public()),
                ]),
                format!("{comment} (a number)"),
            ));
        } else {
            rules.push(flag_rule(
                "string_flag",
                &flag_name,
                IndexMap::from([
                    ("build_setting_default".to_string(), AttrValue::Str(default)),
                    ("values".to_string(), AttrValue::strings(allowed)),
                    ("visibility".to_string(), public()),
                ]),
                format!("{comment} (--{switch}-{}=VALUE; `yes` is the bare option)", flag.option),
            ));
        }
        for value in values {
            rules.push(setting_rule(name, &flag_name, value));
        }
    }
    // The combinations configure refuses: one config_setting over every option it names.
    for (setting, flags) in &state.error_settings {
        let flag_values: IndexMap<String, AttrValue> = flags
            .iter()
            .map(|(name, on)| {
                let stepped_aside = taken.contains(name)
                    || state
                        .hand_targets
                        .get(name)
                        .is_some_and(|kind| !FLAG_KINDS.contains(&kind.as_str()));
                let flag_name = if stepped_aside {
                    format!("{name}_option")
                } else {
                    name.clone()
                };
                (
                    format!(":{flag_name}"),
                    AttrValue::from(if *on { "True" } else { "False" }),
                )
            })
            .collect();
        rules.push(Statement::Rule(Rule {
            kind: "config_setting".to_string(),
            name: setting.clone(),
            attrs: IndexMap::from([("flag_values".to_string(), AttrValue::Dict(flag_values))]),
            comments: Vec::new(),
            load_from: None,
            load_symbol: None,
        }));
    }
    rules
}

// -- Python's text and path rules ---------------------------------------------------------

/// `Path.read_text(encoding="utf-8", errors="replace")`: undecodable bytes replaced, `\r\n` and
/// `\r` translated to `\n` (universal newlines).
fn read_text(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    if !text.contains('\r') {
        return Ok(text.into_owned());
    }
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// `Path.name`: the last component, as text.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Python's `str()` of a decided scalar.
fn scalar_text(value: &dec::Scalar) -> String {
    match value {
        dec::Scalar::Str(text) => text.clone(),
        dec::Scalar::Int(number) => number.to_string(),
    }
}

/// `posixpath.dirname`: everything before the last `/`, trailing slashes of the head dropped.
fn dirname(path: &str) -> String {
    let Some(i) = path.rfind('/') else {
        return String::new();
    };
    let head = &path[..=i];
    if head.chars().all(|c| c == '/') {
        head.to_string()
    } else {
        head.trim_end_matches('/').to_string()
    }
}

/// `posixpath.join(a, b)` for two segments.
fn path_join(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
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

/// Python's `repr()` of a string.
fn py_repr(text: &str) -> String {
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

/// Python's `repr()` of a list of strings.
fn py_repr_strings(items: &[String]) -> String {
    let parts: Vec<String> = items.iter().map(|s| py_repr(s)).collect();
    format!("[{}]", parts.join(", "))
}

/// Python's `repr()` of an attribute value: the literals as Python spells them, the dataclasses
/// (`Raw`, `Call`) as `dataclasses` renders them.
fn py_repr_value(value: &AttrValue) -> String {
    match value {
        AttrValue::Str(text) => py_repr(text),
        AttrValue::Int(number) => number.to_string(),
        AttrValue::Bool(true) => "True".to_string(),
        AttrValue::Bool(false) => "False".to_string(),
        AttrValue::None => "None".to_string(),
        AttrValue::Raw(raw) => format!("Raw(text={})", py_repr(&raw.text)),
        AttrValue::Call(call) => {
            let args: Vec<String> = call.args.iter().map(py_repr_value).collect();
            let kwargs: Vec<String> = call
                .kwargs
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr(k), py_repr_value(v)))
                .collect();
            format!(
                "Call(fn={}, args=[{}], kwargs={{{}}}, comments={}, returns_list={}, from_decision={})",
                py_repr(&call.fn_name),
                args.join(", "),
                kwargs.join(", "),
                py_repr_strings(&call.comments),
                if call.returns_list { "True" } else { "False" },
                if call.from_decision { "True" } else { "False" },
            )
        }
        AttrValue::List(items) => {
            let parts: Vec<String> = items.iter().map(py_repr_value).collect();
            format!("[{}]", parts.join(", "))
        }
        AttrValue::Dict(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr(k), py_repr_value(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expectations are the Python's (`tools.convert.project`, run from outside the
    /// repository).
    #[test]
    fn test_subst_header_dirs_follow_the_spelling_of_the_includes() {
        // BIND: `<isc/platform.h>` is found from lib/isc/include, not from the directory that
        // also holds isc/stdio.h; a header only ever included by its bare name keeps its own.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["lib/isc/include/isc", "lib/irs/include/irs", "gen", "bin"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("lib/isc/include/isc/stdio.h"), "#include <stdio.h>\n").unwrap();
        fs::write(
            root.join("bin/tool.c"),
            "#include <isc/platform.h>\n# include \"irs/netdb.h\"\n#include <netdb.h>\n#include \"paths.h\"\n\
             #include \"../gen/paths.h\"\n",
        )
        .unwrap();
        let headers = [
            "lib/isc/include/isc/platform.h".to_string(),
            "lib/irs/include/irs/netdb.h".to_string(),
            "gen/paths.h".to_string(),
            "top.h".to_string(),
        ];
        assert_eq!(
            subst_header_dirs(root, &headers),
            BTreeSet::from([
                "gen".to_string(),
                "lib/irs/include".to_string(),
                "lib/isc/include".to_string(),
            ])
        );
        assert!(subst_header_dirs(root, &["top.h".to_string()]).is_empty());
    }

    #[test]
    fn label_repos_names_the_repositories_of_labels() {
        let repos = label_repos("\"@openssl//:crypto\" \"@mbedtls\" \"@a.b-c//x\" \"@1bad//:x\" \"@x\"");
        let mut sorted: Vec<&String> = repos.iter().collect();
        sorted.sort();
        assert_eq!(sorted, ["a.b-c", "mbedtls", "openssl", "x"]);
    }

    #[test]
    fn confined_visibility_is_private_or_the_root_subpackages() {
        assert_eq!(confined_visibility("", false), "//visibility:private");
        assert_eq!(confined_visibility("", true), "//:__subpackages__");
        assert_eq!(
            confined_visibility("third_party/x", true),
            "//third_party/x:__subpackages__"
        );
    }

    #[test]
    fn split_bodies_are_the_main_name_with_a_number() {
        assert!(is_split_body("autoconf_1", "autoconf"));
        assert!(is_split_body("autoconf_12", "autoconf"));
        assert!(!is_split_body("autoconf_", "autoconf"));
        assert!(!is_split_body("autoconf_x", "autoconf"));
        assert!(!is_split_body("autoconf", "autoconf"));
        assert!(!is_split_body("other_1", "autoconf"));
    }

    #[test]
    fn plus_constant_follows_python() {
        assert_eq!(
            plus_constant(None, "C_STD_OPTS"),
            AttrValue::Raw(Raw::new("C_STD_OPTS"))
        );
        assert_eq!(
            plus_constant(Some(&AttrValue::List(Vec::new())), "C_STD_OPTS"),
            AttrValue::Raw(Raw::new("C_STD_OPTS"))
        );
        assert_eq!(
            plus_constant(Some(&AttrValue::Raw(Raw::new("X + Y"))), "C_STD_OPTS"),
            AttrValue::Raw(Raw::new("X + Y + C_STD_OPTS"))
        );
        assert_eq!(
            plus_constant(Some(&AttrValue::strings(["-fno-builtin", "-DX=1"])), "CXX_STD_OPTS"),
            AttrValue::Raw(Raw::new("[\"-fno-builtin\", \"-DX=1\"] + CXX_STD_OPTS"))
        );
    }

    #[test]
    fn gnulib_file_list_reads_only_gnulib_comp() {
        let sources = IndexMap::from([
            (
                "m4/gnulib-comp.m4".to_string(),
                "AC_DEFUN([gl_FILE_LIST], [\n  lib/a.c\n  m4/x.m4\n  m4/sub/y.m4\n])\n".to_string(),
            ),
            (
                "m4/other.m4".to_string(),
                "AC_DEFUN([gl_FILE_LIST], [m4/no.m4])".to_string(),
            ),
        ]);
        let mut listed: Vec<String> = gnulib_file_list(&sources).into_iter().collect();
        listed.sort();
        assert_eq!(listed, ["x.m4", "y.m4"]);
        assert!(gnulib_file_list(&IndexMap::new()).is_empty());
    }

    #[test]
    fn repo_bazel_metadata_alone() {
        let state = <ProjectState as Default>::default();
        let text = repo_bazel(&state, true).expect("metadata asks for a REPO.bazel");
        assert_eq!(
            text,
            format!(
                "# @gener{}: REPO.bazel, the module's defaults, by rules_cc_autoconf convert; do not edit.\n\
                 # The repository's defaults: REPO.bazel applies to every package of the module.\n\
                 repo(\n    # The license metadata every target carries (autoconf.bzl's package_metadata).\n    \
                 default_package_metadata = [\"//:package_metadata\"],\n)\n",
                "ated"
            )
        );
    }

    #[test]
    fn module_bazel_text_prefers_the_overrides() {
        let result = ProjectResult {
            package: Package::new("", ""),
            module_bazel: String::new(),
            notes: Vec::new(),
            name: "GNU grep".to_string(),
            version: "3.11".to_string(),
            homepage: None,
            subdirs: Vec::new(),
            subdir_gates: IndexMap::new(),
            manual_package: None,
            tarname: "grep".to_string(),
            extra_files: IndexMap::new(),
            option_names: Vec::new(),
            state: None,
            source_tree_modules: Vec::new(),
            external_modules: IndexMap::new(),
            module_attrs: IndexMap::new(),
            uses_skylib: true,
            tools: Vec::new(),
            command: Some("cmd".to_string()),
        };
        assert_eq!(result.module_name(), "grep");
        let text = module_bazel_text(&result, "0.1.0", None, Some("3.11.bcr.1"), Some("gnugrep"));
        assert!(text.contains("name = \"gnugrep\""));
        assert!(text.contains("version = \"3.11.bcr.1\""));
        assert!(text.contains("bazel_dep(name = \"rules_cc_autoconf\", version = \"0.1.0\")"));
        assert!(text.contains("bazel_dep(name = \"bazel_skylib\""));
        let text = module_bazel_text(&result, "0.1.0", Some("/opt/rules"), None, Some(""));
        assert!(text.contains("name = \"grep\""));
        assert!(text.contains("version = \"3.11\""));
        assert!(text.contains("path = \"/opt/rules\""));
    }

    #[test]
    fn confine_visibility_marks_the_unmarked_rules() {
        let mut package = Package::new("", "");
        package.targets.push(Target::new("autoconf"));
        let mut plain = Rule::new("cc_library", "plain");
        plain.attrs.insert("srcs".to_string(), AttrValue::strings(["a.c"]));
        let mut module = Rule::new("cc_library", "module");
        module
            .attrs
            .insert("visibility".to_string(), AttrValue::strings(MODULE_PACKAGES));
        let mut public = Rule::new("cc_library", "public");
        public
            .attrs
            .insert("visibility".to_string(), AttrValue::strings(["//visibility:public"]));
        package.after.extend([
            Statement::Rule(plain),
            Statement::Rule(module),
            Statement::Rule(public),
            Statement::Raw(Raw::new("exports_files([\"x\"])")),
        ]);
        confine_visibility(&mut package, "//:__subpackages__");
        assert_eq!(package.targets[0].visibility, "//:__subpackages__");
        let visibilities: Vec<Option<AttrValue>> = package
            .after
            .iter()
            .map(|st| match st {
                Statement::Rule(rule) => rule.attrs.get("visibility").cloned(),
                _ => None,
            })
            .collect();
        assert_eq!(
            visibilities,
            vec![
                Some(AttrValue::strings(["//:__subpackages__"])),
                Some(AttrValue::strings(["//:__subpackages__"])),
                Some(AttrValue::strings(["//visibility:public"])),
                None,
            ]
        );
    }

    #[test]
    fn python_path_rules() {
        assert_eq!(dirname("lib/config.h"), "lib");
        assert_eq!(dirname("config.h"), "");
        assert_eq!(dirname("/config.h"), "/");
        assert_eq!(dirname("a/b//c.h"), "a/b");
        assert_eq!(path_join("", "x.h"), "x.h");
        assert_eq!(path_join("src", "../x.h"), "src/../x.h");
        assert_eq!(path_join("src/", "x.h"), "src/x.h");
        assert_eq!(path_join("src", "/abs.h"), "/abs.h");
        assert_eq!(normpath("src/../x.h"), "x.h");
        assert_eq!(normpath("src/./sub/../mkcustom.h"), "src/mkcustom.h");
        assert_eq!(normpath("../up.h"), "../up.h");
        assert_eq!(
            split_entry("config.h"),
            ("config.h".to_string(), "config.h.in".to_string())
        );
        assert_eq!(
            split_entry("lib/config.h:lib/config.hin"),
            ("lib/config.h".to_string(), "lib/config.hin".to_string())
        );
        assert_eq!(
            split_entry("config.h:"),
            ("config.h".to_string(), "config.h.in".to_string())
        );
    }

    #[test]
    fn python_repr_rules() {
        assert_eq!(
            py_repr_strings(&["-Wno-x".to_string(), "it's".to_string()]),
            "['-Wno-x', \"it's\"]"
        );
        assert_eq!(
            py_repr_value(&AttrValue::Dict(IndexMap::from([("k".to_string(), AttrValue::Int(1))]))),
            "{'k': 1}"
        );
        assert_eq!(py_repr_value(&AttrValue::Bool(true)), "True");
        assert_eq!(py_repr_value(&AttrValue::None), "None");
        assert_eq!(py_repr_value(&AttrValue::Raw(Raw::new("X"))), "Raw(text='X')");
        assert_eq!(splitlines("a\nb\r\nc\rd"), vec!["a", "b", "c", "d"]);
        assert_eq!(splitlines("a\n"), vec!["a"]);
    }
}
