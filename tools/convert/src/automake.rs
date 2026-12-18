//! The cc_library and cc_binary targets of the automake tree: LDADD / LIBADD as deps, the
//! include-directory and gnulib dependencies, link order, program aliases.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::common::{
    CONFIG_HEADERS, LIBRARY_RE, SOURCE_SUFFIXES, compatible_with, config_deps, dict_literal, header_patterns,
    headers_glob, list_literal, platform_exceptions, source_label,
};
use crate::dataflow::{self as df, Cond};
use crate::decisions::{self as dec, DecisionError};
use crate::emit::label_sort_key;
use crate::gnulibmk::{self, Makefile, Program, Source};
use crate::ir::{AttrValue, Package, Raw, Rule, Statement, strings};
use crate::libraries as registry_libraries;
use crate::lower;
use crate::makefiles::{
    am_block, archive_twin, automake_tree, configured_makefile_dirs, expand_make_vars, library_target, make_var_name,
    parse_tree_makefile,
};
use crate::project::{GATED_RULE_KINDS, SubdirGate};
use crate::sources::{
    COMPILED_SUFFIXES, am_arms, am_condition, am_decision, arm_selects, built_sources, conditional_sources,
    copts_value, defines_value, directory_generated_headers, generated_files, generated_sources, includes_value,
    preprocessor_flags, probe_conditioned_srcs, record_generated_headers, record_makefile_standards, root_textual,
    single_arm, srcs_value, textual_includes, with_headers,
};
use crate::translate::{ProjectState, describe, describe_in, slug};

/// The libraries `_programs_tree` found: archive name (and `dir/archive`) -> label.
pub type Libraries = IndexMap<String, String>;

/// The select() arms of an attribute: arm label -> the words that apply there.
pub type Arms = IndexMap<String, Vec<String>>;

/// What a dependency exports: label -> the header paths or names consumers may include.
pub type Exports = IndexMap<String, IndexSet<String>>;

/// One Makefile of the tree: its directory, path, text and parse.
pub type TreeEntry = (String, PathBuf, String, Makefile);

/// The `visibility` of what `make install` ships; nothing for the rest, which the project's
/// visibility pass confines (`project._confine_visibility`).
pub(crate) fn public(installed: bool) -> IndexMap<String, AttrValue> {
    if installed {
        IndexMap::from([("visibility".to_string(), AttrValue::from(vec!["//visibility:public"]))])
    } else {
        IndexMap::new()
    }
}

/// The `$(X_LIB)` variables of an LDADD / LIBADD line (a pkg-config `$(X_LIBS)` the registry
/// answers is a dep instead, see `link_items`).  A variable configure only ever sets to `-l`
/// words of libraries the registry provides (`LIBLZMA` = `-llzma`, the module `xz` probed
/// through the main target) names libraries that are every target's deps already
/// (`configure_libs`): its linkopts would ask the linker for a system copy, so it is left out.
/// The substitutions configure appends to LIBS for a system library (`configure_link_vars`,
/// `-ldl` from AC_SEARCH_LIBS([dlopen], [dl])) come first, on every line: LIBS is on every link.
pub(crate) fn link_vars(items: &[String], state: &ProjectState) -> Vec<String> {
    let mut out: Vec<String> = state.configure_link_vars.clone();
    for item in items {
        if let Some(name) = make_var_name(item)
            && !out.contains(&name)
            && !state.pkg_libs.contains_key(&name)
            && !registry_covered(&name, state)
        {
            out.push(name);
        }
    }
    out
}

/// Whether every value configure substitutes for `name` is `-l` words of registry libraries
/// (or empty), with at least one such word.
pub(crate) fn registry_covered(name: &str, state: &ProjectState) -> bool {
    let words: Vec<&str> = state
        .subst_values
        .get(name)
        .map(|values| values.iter().flat_map(|value| value.split_whitespace()).collect())
        .unwrap_or_default();
    !words.is_empty()
        && words
            .iter()
            .all(|word| word.starts_with("-l") && state.configure_libs.contains_key(&word[2..]))
}

/// `toolchains` naming the main autoconf target when a define reads one of its make
/// variables (`PPPD_RUNTIME_DIR=\"$(PPPD_RUNTIME_DIR)\"`, a value option's); nothing otherwise.
/// The target is the root package's, where the value options live.
pub(crate) fn template_var_toolchains(
    defines: &[String],
    define_arms: &Arms,
    state: &ProjectState,
) -> IndexMap<String, AttrValue> {
    let reads_variable = defines
        .iter()
        .chain(define_arms.values().flatten())
        .any(|d| d.contains("$("));
    if !reads_variable {
        return IndexMap::new();
    }
    let label = if state.package_path.is_empty() || state.package_path == "." {
        ":autoconf"
    } else {
        "//:autoconf"
    };
    IndexMap::from([("toolchains".to_string(), AttrValue::from(vec![label]))])
}

/// The one `autoconf_linkopts` target every program and library links against.
pub(crate) fn ensure_linkopts(package: &mut Package, link_vars: &[String]) {
    let existing = package.after.iter_mut().find_map(|statement| match statement {
        Statement::Rule(rule) if rule.kind == "autoconf_linkopts" => Some(rule),
        _ => None,
    });
    match existing {
        None => {
            let mut rule = Rule::new("autoconf_linkopts", "linkopts");
            rule.attrs
                .insert("vars".to_string(), AttrValue::from(link_vars.to_vec()));
            rule.attrs
                .insert("deps".to_string(), AttrValue::from(vec![":autoconf"]));
            rule.comments
                .push("Makefile.am: the $(X_LIB) variables the programs and libraries link against.".to_string());
            rule.load_from = Some("//autoconf:autoconf_linkopts.bzl".to_string());
            package.after.push(Statement::Rule(rule));
        }
        Some(rule) => {
            let mut merged: BTreeSet<String> = strings(rule.attrs.get("vars"))
                .expect("the linkopts target's vars is a list")
                .into_iter()
                .collect();
            merged.extend(link_vars.iter().cloned());
            rule.attrs.insert("vars".to_string(), AttrValue::strings(merged));
        }
    }
}

/// `mpz/abs$U.lo`, `mpq/add.lo`, `rand/randmt.o`: an object file of another directory's sources
/// (automake's `$U` is the ansi2knr suffix variable).
static OBJECT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<dir>[^/$@]+)/(?P<name>[^/$]+)(?:\$U|\$\(U\))?\.l?o\n?\z").expect("a valid pattern")
});

/// The one library of `directory` among the archives `programs_tree` emitted (keyed
/// `dir/libfoo.la` and `libfoo.la`), or None when there is none or several.
pub(crate) fn directory_library(directory: &str, libraries: &Libraries) -> Option<String> {
    let prefix = format!("{directory}/");
    let labels: IndexSet<&String> = libraries
        .iter()
        .filter(|(archive, _)| archive.starts_with(&prefix))
        .map(|(_, label)| label)
        .collect();
    if labels.len() == 1 {
        labels.first().map(|label| (*label).clone())
    } else {
        None
    }
}

/// An LDADD / LIBADD line as Bazel deps (libraries of the tree, registry modules for the
/// `-l` names tools/convert/libraries.py knows) and linkopts (other `-l`, `-L`); anything else
/// is a `link` decision.  With `state`, the configure-found registry libraries (LIBS) join every
/// target's deps (one configure only probes under an option, `state.library_arms`, joins that
/// option's arm of `dep_arms`), and a pkg-config `$(X_LIBS)` is the registry library it stands
/// for.  With `under_condition`, the line is one automake conditional's words and the caller
/// puts the result in that conditional's select() arm: LIBS are not seeded again (they are in
/// the unconditional deps already) and a library found under an option is not noted as linked
/// unconditionally.
#[allow(clippy::too_many_arguments)]
pub(crate) fn link_items(
    items: &[String],
    libraries: &Libraries,
    notes: &mut Vec<String>,
    makefile_name: &str,
    owner: &str,
    decisions: &mut dec::Decisions,
    mut state: Option<&mut ProjectState>,
    mut dep_arms: Option<&mut Arms>,
    under_condition: bool,
) -> Result<(Vec<String>, Vec<String>), DecisionError> {
    let seeded: Vec<String> = match state.as_deref() {
        Some(state) if !under_condition => state.configure_libs.values().cloned().collect(),
        _ => Vec::new(),
    };
    let mut deps: Vec<String> = seeded
        .iter()
        .filter(|label| {
            state
                .as_deref()
                .is_none_or(|state| !state.library_arms.contains_key(*label))
        })
        .cloned()
        .collect();
    for label in &seeded {
        let Some(arm) = state
            .as_deref()
            .and_then(|state| state.library_arms.get(label).cloned())
        else {
            continue;
        };
        match dep_arms.as_deref_mut() {
            None => {
                deps.push(label.clone());
                notes.push(format!(
                    "{makefile_name}: {owner} links {label}, found under {arm}, unconditionally (no select() here)"
                ));
            }
            Some(dep_arms) => {
                let arm_deps = dep_arms.entry(arm).or_default();
                if !arm_deps.contains(label) {
                    arm_deps.push(label.clone());
                }
            }
        }
    }
    let mut linkopts: Vec<String> = Vec::new();
    let directory = {
        let stripped = makefile_name.rsplit_once('/').map_or("", |(directory, _)| directory);
        let stripped = stripped.trim_end_matches('/');
        if stripped.is_empty() {
            ".".to_string()
        } else {
            stripped.to_string()
        }
    };
    for item in items {
        let library = LIBRARY_RE.captures(item);
        let obj = OBJECT_RE.captures(item);
        let obj_dir: Option<String> = obj.as_ref().map(|m| m["dir"].to_string());
        let directory_library_label = obj_dir.as_deref().and_then(|dir| directory_library(dir, libraries));
        let var = make_var_name(item);
        let mut registry = if item.starts_with("-l") {
            registry_libraries::known(item)
        } else {
            None
        };
        if let Some(found) = &registry
            && let Some(state) = state.as_deref()
            && found.module == state.module_name()
        {
            registry = None; // the project itself (readline's examples link -lreadline): a tree library or a linkopt
        }
        let library_label = library
            .as_ref()
            .and_then(|m| m.get(2))
            .and_then(|archive| libraries.get(archive.as_str()));
        if let Some(label) = library_label {
            if !deps.contains(label) {
                deps.push(label.clone());
            }
        } else if let Some(found) = registry {
            if !deps.contains(&found.label) {
                deps.push(found.label.clone());
            }
            if let Some(state) = state.as_deref_mut() {
                state
                    .external_modules
                    .insert(found.module.clone(), found.version.clone());
            }
            notes.push(format!(
                "{makefile_name}: {owner} links {item}: the registry module {} ({})",
                found.module, found.label
            ));
        } else if item.starts_with("-l") || item.starts_with("-L") {
            linkopts.push(item.clone());
        } else if let (Some(dir), Some(label)) = (obj_dir.as_deref(), directory_library_label.as_deref()) {
            // gmp's `libgmp_la_LIBADD = mpz/abs$U.lo mpq/add.lo ...`: the objects of a subdirectory's
            // own library, listed one by one; the library they belong to is the dependency.
            if !deps.iter().any(|d| d == label) {
                deps.push(label.to_string());
                notes.push(format!(
                    "{makefile_name}: {owner} links the objects of {dir}/ ({item}, ...): a dependency on {label}"
                ));
            }
        } else if let (Some(var_name), Some(state_ref)) = (
            var.as_deref(),
            state
                .as_deref_mut()
                .filter(|state| var.as_deref().is_some_and(|v| state.pkg_libs.contains_key(v))),
        ) {
            // `$(FUSE_LIBS)`: a package found through pkg-config; the registry library it stands
            // for.  Found under a configure option (grep's `$(PCRE_LIBS)` behind
            // --enable-perl-regexp), it is a dependency in that option's select() arm.
            let labels: Vec<String> = state_ref.pkg_libs[var_name].clone();
            let cond: Option<Cond> = state_ref.pkg_conditions.get(var_name).cloned();
            let arm = option_arm(cond.as_ref(), state_ref);
            if let (Some(arm), Some(dep_arms)) = (arm.as_deref(), dep_arms.as_deref_mut()) {
                let arm_deps = dep_arms.entry(arm.to_string()).or_default();
                for label in &labels {
                    if !arm_deps.contains(label) {
                        arm_deps.push(label.clone());
                    }
                }
            } else {
                if under_condition {
                    // the caller's conditional is the arm
                } else if arm.is_some() {
                    notes.push(format!(
                        "{makefile_name}: {owner} links {item} under a configure option, which a library's deps do \
                         not model; linked unconditionally"
                    ));
                } else if let Some(cond) = &cond
                    && *cond != Cond::TRUE
                {
                    notes.push(format!(
                        "{makefile_name}: {owner} links {item}, found under `{}`, which no select() over one option \
                         expresses; linked unconditionally",
                        describe(cond)
                    ));
                }
                let added: Vec<String> = labels.into_iter().filter(|label| !deps.contains(label)).collect();
                deps.extend(added);
            }
        } else if var.is_none() {
            let decision = decisions.resolve(&dec::Request::new(
                format!("link:{directory}/{owner}:{item}"),
                "link",
                makefile_name,
                format!(
                    "{owner} links {item}{}",
                    if library.is_some() {
                        ", a library the converter did not find"
                    } else {
                        ", which is neither a library of the tree nor a -l option"
                    }
                ),
            ))?;
            match decision {
                None => notes.push(format!(
                    "{makefile_name}: {owner} links {item}; left out (link decision missing or IGNORE)"
                )),
                Some(decision) if decision.ignore() => notes.push(format!(
                    "{makefile_name}: {owner} links {item}; left out (link decision missing or IGNORE)"
                )),
                Some(decision) => {
                    if let Some(dep) = decision.dep {
                        if !deps.contains(&dep) {
                            deps.push(dep);
                        }
                    } else if let Some(linkopt) = decision.linkopt {
                        linkopts.push(linkopt);
                    }
                }
            }
        }
    }
    if let Some(dep_arms) = dep_arms
        && !dep_arms.is_empty()
    {
        // A library the line links on its own (`-lgmp` in LDADD) is unconditional whatever arm
        // its probe sat in; Bazel rejects a label in both the list and a select() arm.
        for arm_deps in dep_arms.values_mut() {
            arm_deps.retain(|label| !deps.contains(label));
        }
    }
    Ok((deps, linkopts))
}

/// The deps of a target: the list, plus one `select()` per arm label whose labels apply only
/// there (a library linked under an automake conditional, a registry library probed under one
/// configure option).
pub(crate) fn deps_value(deps: &[String], arms: &Arms) -> AttrValue {
    if arms.is_empty() {
        return AttrValue::from(deps.to_vec());
    }
    let sorted = |words: &[String]| {
        let mut out = words.to_vec();
        out.sort();
        out
    };
    AttrValue::Raw(Raw::new(format!(
        "{} + {}",
        list_literal(deps, "    "),
        arm_selects(arms, &sorted).join(" + ")
    )))
}

/// One library `programs_tree` emits: the Makefile it came from (an index into the tree), its
/// automake canonical name, its rule name and the alias carrying its archive name, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Emitted {
    /// Index of the library's Makefile in the tree.
    index: usize,
    /// Automake canonical name (`libgzip_a`).
    canonical: String,
    /// The cc_library's name.
    name: String,
    /// The alias carrying the archive name, when the plain name was taken.
    alias: Option<String>,
}

/// A cc_library per library and a cc_binary per program of every
/// Makefile.am in the tree (the gnulib libraries themselves come from their gnulib.mk).
pub fn programs_tree(
    package: &mut Package,
    src: &Path,
    decisions: &mut dec::Decisions,
    state: &mut ProjectState,
    notes: &mut Vec<String>,
) -> Result<(), DecisionError> {
    let gnulib_dirs: IndexSet<String> = state.gnulib_libraries.iter().map(|lib| lib.directory.clone()).collect();
    let skip: IndexSet<String> = state.config_subdirs.iter().cloned().collect();
    let extra = configured_makefile_dirs(state);
    let mut tree: Vec<TreeEntry> = Vec::new();
    for (directory, makefile, text) in automake_tree(src, &skip, &extra)? {
        let mk = parse_tree_makefile(
            &directory,
            &makefile,
            &text,
            Some(src),
            Some(&mut *state),
            Some(&mut *notes),
        );
        tree.push((directory, makefile, text, mk));
    }
    let directory_gates = directory_gates(&mut tree, decisions, notes)?;
    let mut libraries: Libraries = IndexMap::new(); // archive basename -> label
    for lib in &state.gnulib_libraries {
        libraries
            .entry(lib.archive.clone())
            .or_insert_with(|| lib.label.clone());
        libraries
            .entry(os_path_basename(&lib.archive))
            .or_insert_with(|| lib.label.clone());
        if !lib.directory.is_empty() {
            libraries
                .entry(format!("{}/{}", lib.directory, lib.archive))
                .or_insert_with(|| lib.label.clone());
        }
    }
    let mut emitted: Vec<Emitted> = Vec::new();
    // library target name -> the config_setting it exists under
    let mut gates: IndexMap<String, String> = IndexMap::new();
    let mut taken: IndexSet<String> = tree
        .iter()
        .flat_map(|(directory, _makefile, _text, mk)| {
            mk.programs.values().map(move |p| {
                if directory.is_empty() {
                    p.name.clone()
                } else {
                    format!("{directory}/{}", p.name)
                }
            })
        })
        .collect();
    let text_of: IndexMap<&str, &str> = tree
        .iter()
        .map(|(directory, _makefile, text, _mk)| (directory.as_str(), text.as_str()))
        .collect();
    for (index, (directory, makefile, text, mk)) in tree.iter().enumerate() {
        let file_name = makefile
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let makefile_name = if directory.is_empty() {
            file_name
        } else {
            format!("{directory}/{file_name}")
        };
        for (canonical, library) in &mk.libraries {
            let archive_dir = if library.archive.is_empty() {
                directory.clone()
            } else {
                os_path_dirname(&os_path_join(directory, &library.archive))
            };
            if gnulib_dirs.contains(directory)
                || gnulib_dirs.contains(&archive_dir)
                || (library.sources.is_empty() && library.libadd.is_empty())
            {
                continue;
            }
            // teckit's `lib_LTLIBRARIES = libTECkit_x86.la` under `if OLD_LIB_NAMES`, else the plain
            // names: a library listed only inside an automake conditional exists as the
            // conditional does (ALWAYS, NEVER, or a config_setting it is compatible with).
            let conds: Vec<String> = mk
                .conditional_variables
                .iter()
                .filter(|(var, _)| var.ends_with("_LIBRARIES") || var.ends_with("_LTLIBRARIES"))
                .flat_map(|(_, entries)| entries.iter())
                .filter(|(word, _)| *word == library.archive)
                .map(|(_, c)| c.clone())
                .collect::<BTreeSet<String>>()
                .into_iter()
                .collect();
            let listed_plain = mk.variables.iter().any(|(var, words)| {
                (var.ends_with("_LIBRARIES") || var.ends_with("_LTLIBRARIES")) && words.contains(&library.archive)
            });
            let mut gate: Option<String> = None;
            if !conds.is_empty() && !listed_plain {
                if conds.len() > 1 {
                    notes.push(format!(
                        "{makefile_name}: {} is listed under {} conditionals ({}); built unconditionally",
                        library.archive,
                        conds.len(),
                        conds.join(", ")
                    ));
                } else {
                    let (verdict, resolved) = resolve_conditional(&conds[0], state, decisions)?;
                    gate = resolved;
                    if verdict == Verdict::Never {
                        notes.push(format!(
                            "{makefile_name}: {} left out (`if {}` is never true here)",
                            library.archive, conds[0]
                        ));
                        continue;
                    }
                    if verdict != Verdict::Holds && gate.is_none() {
                        let decision = decisions.resolve(&dec::Request {
                            key: format!("am_conditional:{}", conds[0]),
                            kind: "am_conditional".to_string(),
                            where_: format!("{makefile_name} ({})", library.archive),
                            summary: format!("{} is built only `if {}`", library.archive, conds[0]),
                            context: am_block(text, &makefile_name, &conds[0]),
                        })?;
                        match decision {
                            Some(decision) if !decision.never() => gate = decision.arm,
                            _ => {
                                notes.push(format!(
                                    "{makefile_name}: {} left out (`if {}` undecided or never)",
                                    library.archive, conds[0]
                                ));
                                continue;
                            }
                        }
                    }
                }
            }
            let (name, alias) = library_target(directory, &library.archive, &taken);
            if let Some(gate) = truthy(gate.as_deref()) {
                gates.insert(name.clone(), gate.to_string());
            }
            taken.insert(name.clone());
            libraries
                .entry(library.archive.clone())
                .or_insert_with(|| format!(":{name}"));
            // LDADD names it by file (`sed/libver.a` as `libver.a` in LIBRARY_RE's
            // terms): the archive name alone finds it too.
            libraries
                .entry(os_path_basename(&library.archive))
                .or_insert_with(|| format!(":{name}"));
            if !directory.is_empty() {
                // the objects of its directory, listed in another Makefile's LIBADD (OBJECT_RE)
                libraries
                    .entry(format!("{directory}/{}", library.archive))
                    .or_insert_with(|| format!(":{name}"));
            }
            emitted.push(Emitted {
                index,
                canonical: canonical.clone(),
                name,
                alias,
            });
        }
    }
    // A hand-written Makefile.in has a static and a libtool rule for one library (BIND's
    // `libirs.@SA@` and `libirs.la`) and names it `libirs.@A@` where it links it: the library
    // is found under the other spelling too, where no library of the tree has that name.
    for e in &emitted {
        let (directory, makefile, _text, mk) = &tree[e.index];
        if makefile.file_name().is_some_and(|name| name == "Makefile.am") {
            continue;
        }
        let Some(twin) = archive_twin(&mk.libraries[&e.canonical].archive) else {
            continue;
        };
        libraries
            .entry(os_path_basename(&twin))
            .or_insert_with(|| format!(":{}", e.name));
        if !directory.is_empty() {
            libraries
                .entry(format!("{directory}/{twin}"))
                .or_insert_with(|| format!(":{}", e.name));
        }
        libraries.entry(twin).or_insert_with(|| format!(":{}", e.name));
    }
    // Public headers: what automake installs.  A Makefile.am that installs
    // headers but builds no library (libssh2's top level, for include/) hands
    // them to the tree's one installed library, or to a shared `exported_headers`.
    let installed_by_dir: IndexMap<String, Vec<String>> = tree
        .iter()
        .filter(|(directory, _m, _t, _mk)| !gnulib_dirs.contains(directory))
        .map(|(directory, _m, _t, mk)| (directory.clone(), installed_headers(mk, directory, src)))
        .collect();
    let directory_of = |e: &Emitted| tree[e.index].0.as_str();
    let library_of = |e: &Emitted| &tree[e.index].3.libraries[&e.canonical];
    let mut hdrs_of: IndexMap<String, Vec<String>> = emitted
        .iter()
        .map(|e| {
            (
                e.name.clone(),
                installed_by_dir.get(directory_of(e)).cloned().unwrap_or_default(),
            )
        })
        .collect();
    let orphans: Vec<String> = installed_by_dir
        .iter()
        .filter(|(directory, _)| !emitted.iter().any(|e| directory_of(e) == directory.as_str()))
        .flat_map(|(_, headers)| headers.iter().cloned())
        .collect();
    let installed_libs: Vec<String> = emitted
        .iter()
        .filter(|e| library_of(e).installed)
        .map(|e| e.name.clone())
        .collect();
    let mut exported_headers_lib: Option<String> = None;
    if !orphans.is_empty() && installed_libs.len() == 1 {
        let target = hdrs_of
            .get_mut(&installed_libs[0])
            .expect("every emitted library has a headers entry");
        let added: Vec<String> = orphans.iter().filter(|h| !target.contains(h)).cloned().collect();
        target.extend(added);
    } else if !orphans.is_empty() {
        let name = "exported_headers".to_string();
        let mut hdrs = orphans.clone();
        hdrs.sort();
        let includes: BTreeSet<String> = orphans.iter().map(|h| dirname_or_dot(h)).collect();
        let mut rule = Rule::new("cc_library", name.clone());
        rule.attrs.insert("hdrs".to_string(), AttrValue::from(hdrs));
        rule.attrs.insert("includes".to_string(), AttrValue::strings(includes));
        rule.attrs
            .insert("visibility".to_string(), AttrValue::from(vec!["//visibility:public"]));
        rule.comments
            .push("The headers automake installs from directories that build no library.".to_string());
        rule.load_from = Some("@rules_cc//cc:cc_library.bzl".to_string());
        package.after.push(Statement::Rule(rule));
        exported_headers_lib = Some(name);
    }
    // What each dependency exports, for the deps / implementation_deps split.
    let mut exports: Exports = IndexMap::new();
    let top_headers: IndexSet<String> = glob_names(src, ".h");
    for label in config_deps(state) {
        let mut names: IndexSet<String> = state
            .config_headers
            .iter()
            .chain(state.subst_headers.iter())
            .map(|h| path_name(h))
            .collect();
        names.extend(top_headers.iter().cloned());
        exports.insert(label, names);
    }
    for lib in &state.gnulib_libraries {
        if !lib.directory.is_empty() {
            let root = src.join(&lib.directory);
            let names: IndexSet<String> = rglob(&root, ".h")
                .into_iter()
                .map(|relative| relative.replace(".in.h", ".h"))
                .collect();
            exports.insert(lib.label.clone(), names);
        }
        exports.insert(lib.private_headers_label.clone(), IndexSet::new());
    }
    exports.insert(":linkopts".to_string(), IndexSet::new());
    for e in &emitted {
        exports.insert(format!(":{}", e.name), hdrs_of[&e.name].iter().cloned().collect());
    }
    if let Some(name) = &exported_headers_lib {
        exports.insert(format!(":{name}"), orphans.iter().cloned().collect());
    }
    // The headers of a library that automake does not install: a
    // `<name>_private_headers` library the library compiles with, which the
    // project's own programs and tests may depend on too (automake's -I. lets
    // them include anything; pkgconf's tests include libpkgconf/path.h).
    // name -> (directories, public headers under them)
    let mut private_of: IndexMap<String, (Vec<String>, Vec<String>)> = IndexMap::new();
    for e in &emitted {
        let directory = directory_of(e);
        let library = library_of(e);
        let dirs: Vec<String> = if !directory.is_empty() {
            vec![directory.to_string()]
        } else {
            library
                .sources
                .iter()
                .filter(|s| s.path.contains('/'))
                .map(|s| s.path.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default())
                .collect::<BTreeSet<String>>()
                .into_iter()
                .collect()
        };
        let mut found: Vec<String> = Vec::new();
        for d in &dirs {
            if src.join(d).is_dir() {
                found.extend(rglob(&src.join(d), ".h").into_iter().map(|h| format!("{d}/{h}")));
            }
        }
        found.sort();
        let public_headers: IndexSet<&String> = hdrs_of[&e.name].iter().collect();
        let private: Vec<&String> = found
            .iter()
            .filter(|h| !public_headers.contains(h) && !h.ends_with(".in.h"))
            .collect();
        if !private.is_empty() {
            let under: BTreeSet<String> = public_headers
                .iter()
                .filter(|h| dirs.iter().any(|d| h.starts_with(&format!("{d}/"))))
                .map(|h| (*h).clone())
                .collect();
            private_of.insert(e.name.clone(), (dirs.clone(), under.into_iter().collect()));
            state
                .private_header_libs
                .insert(format!(":{}", e.name), format!(":{}_private_headers", e.name));
            exports.insert(
                format!(":{}_private_headers", e.name),
                private.into_iter().cloned().collect(),
            );
        }
    }
    // The order of the archives on every LDADD / LIBADD line is their link order: an archive
    // depends on the ones listed after it (grub's libgrubmods.a needs libgrubkern.a, which needs
    // libgrubgcry.a), so the static link resolves their symbols whatever order the deps take.
    // What each library's sources include, against the headers each one publishes: a library
    // that includes another's headers needs it, whichever comes first on a link line.
    let included_by: IndexMap<String, (IndexSet<String>, String)> = emitted
        .iter()
        .map(|e| {
            let directory = directory_of(e);
            let sources: Vec<String> = library_of(e)
                .sources
                .iter()
                .map(|s| {
                    if directory.is_empty() {
                        s.path.clone()
                    } else {
                        format!("{directory}/{}", s.path)
                    }
                })
                .collect();
            (
                format!(":{}", e.name),
                (includes_of(src, &sources), sources_text(src, &sources)),
            )
        })
        .collect();
    let defined_by: IndexMap<&String, IndexSet<String>> = included_by
        .iter()
        .map(|(label, (_, text))| (label, defined_functions(text)))
        .collect();
    let uses = |user: &str, provider: &str| -> bool {
        let Some((included, text)) = included_by.get(user) else {
            return false;
        };
        // A call of a function the provider defines, whatever header declares it (bash's
        // lib/glob calls lib/sh's `fnx_fromfs` through the top-level externs.h).
        let own = defined_by.get(&user.to_string());
        if let Some(functions) = defined_by.get(&provider.to_string()) {
            let theirs: IndexSet<String> = functions
                .iter()
                .filter(|name| !own.is_some_and(|own| own.contains(*name)))
                .cloned()
                .collect();
            if calls_any(text, &theirs) {
                return true;
            }
        }
        // Its installed headers and the ones under its directory.
        let published: Vec<&String> = [provider.to_string(), format!("{provider}_private_headers")]
            .iter()
            .filter_map(|label| exports.get(label))
            .flatten()
            .collect();
        included.iter().filter(|name| name.contains('/')).any(|name| {
            published
                .iter()
                .any(|header| *header == name || header.ends_with(&format!("/{name}")))
        })
    };
    let links_after = link_order_edges(&tree, &libraries, &uses);
    // the names of the rules in package.after, kept up to date below
    let mut rule_names: IndexSet<String> = IndexSet::new();
    let mut scanned = 0usize;
    // Libraries first: programs anywhere may link them.
    for e in &emitted {
        let (directory, _makefile, _text, mk) = &tree[e.index];
        let library = &mk.libraries[&e.canonical];
        let name = e.name.as_str();
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let makefile_name = format!("{prefix}{}", mk.name());
        let mut included: Vec<Source> = library
            .sources
            .iter()
            .filter(|s| s.condition.is_none() && !s.extra)
            .cloned()
            .collect();
        for s in &library.sources {
            if s.extra && s.condition.is_none() {
                notes.push(format!(
                    "{makefile_name}: {}: EXTRA_{}_SOURCES, compiled only through a substituted object list; left out",
                    s.path, library.archive
                ));
            }
        }
        let (extra, mut arms, probe, probe_arms) = conditional_sources(
            &library.sources,
            state,
            decisions,
            &makefile_name,
            &library.archive,
            text_of[directory.as_str()],
            &prefix,
            notes,
        )?;
        included.extend(extra);
        let mut srcs: Vec<String> = included
            .iter()
            .filter(|s| has_suffix(&s.path, &SOURCE_SUFFIXES))
            .map(|s| source_label(&prefix, &s.path))
            .collect();
        srcs.sort();
        let (probe_label, probe_arm_labels) = probe_conditioned_srcs(package, name, &probe, Some(&probe_arms));
        let probe_label = truthy(probe_label.as_deref()).map(str::to_string);
        if let Some(label) = &probe_label {
            srcs.push(label.clone());
        }
        for (arm_label, arm_target) in &probe_arm_labels {
            arms.entry(arm_label.clone()).or_default().push(arm_target.clone());
        }
        let (mut generated, gen_includes) = generated_sources(
            package,
            mk,
            &e.canonical,
            &included,
            &prefix,
            Some(src),
            Some(&mut *state),
            Some(&mut *notes),
        );
        let with_built: Vec<Source> = included.iter().cloned().chain(built_sources(mk, &included)).collect();
        let (written, excluded) = generated_files(
            package,
            mk,
            &prefix,
            &with_built,
            src,
            notes,
            decisions,
            &library.archive,
            Some(&mut *state),
        )?;
        let provided = providing_deps(&excluded, state);
        record_generated_headers(&written, state);
        srcs.retain(|p| !excluded.contains(p));
        generated.extend(written.iter().filter(|g| !srcs.contains(g)).cloned());
        let items = expand_make_vars(&library.libadd, mk, 0);
        let link_vars = link_vars(&items, state);
        if !link_vars.is_empty() {
            ensure_linkopts(package, &link_vars);
        }
        // The registry libraries configure only probes under an option (`state.library_arms`)
        // go into that option's select() arm of the deps, as a program's do.
        let mut dep_arms: Arms = IndexMap::new();
        let (mut deps, mut linkopts) = link_items(
            &items,
            &libraries,
            notes,
            &makefile_name,
            &library.archive,
            decisions,
            Some(&mut *state),
            Some(&mut dep_arms),
            false,
        )?;
        extend_missing(&mut deps, provided);
        // `pppoatm_la_LIBADD = -latm` under `if WITH_LIBATM`: the words join as the conditional
        // resolves (an am_conditional decision, or a flag-free condition that lowers to a
        // constant); an arm a select() would need is reported, not modeled for a library.
        let empty: Vec<(String, String)> = Vec::new();
        for (word, cond) in mk
            .conditional_variables
            .get(&format!("{}_LIBADD", e.canonical))
            .unwrap_or(&empty)
        {
            let (verdict, _arm) = resolve_conditional(cond, state, decisions)?;
            match verdict {
                Verdict::Holds => {
                    let (arm_deps, arm_linkopts) = link_items(
                        std::slice::from_ref(word),
                        &libraries,
                        notes,
                        &makefile_name,
                        &library.archive,
                        decisions,
                        Some(&mut *state),
                        Some(&mut dep_arms),
                        false,
                    )?;
                    extend_missing(&mut deps, arm_deps);
                    extend_missing(&mut linkopts, arm_linkopts);
                }
                Verdict::Never => notes.push(format!(
                    "{makefile_name}: {} links {word} under `if {cond}`, which is never true here",
                    library.archive
                )),
                Verdict::Unsettled(why) => notes.push(format!(
                    "{makefile_name}: {} links {word} under `if {cond}`; left out ({why})",
                    library.archive
                )),
            }
        }
        // The gnulib libraries this archive's own LIBADD names, before the link-order edges below
        // add the ones that merely follow it on a program's LDADD (see `gnulib_deps`).
        let linked_gnulib: IndexSet<String> = state
            .gnulib_libraries
            .iter()
            .filter(|lib| deps.contains(&lib.label))
            .map(|lib| lib.label.clone())
            .collect();
        if let Some(label) = &probe_label {
            deps.push(label.clone()); // the conditional sources reach the compiler through deps
        }
        // The arm sources' headers, in the arm alone: off its platform the target's conditions
        // name checks the autoconf target does not run there, and analyzing it fails.
        for (arm_label, arm_target) in &probe_arm_labels {
            let arm_deps = dep_arms.entry(arm_label.clone()).or_default();
            if !arm_deps.contains(arm_target) {
                arm_deps.push(arm_target.clone());
            }
        }
        if let Some(after) = links_after.get(&format!(":{name}")) {
            extend_missing(&mut deps, after.clone());
        }
        extend_missing(&mut deps, config_deps(state));
        if !link_vars.is_empty() {
            deps.push(":linkopts".to_string());
        }
        if let Some(exported) = &exported_headers_lib
            && !deps.contains(&format!(":{exported}"))
        {
            deps.push(format!(":{exported}"));
        }
        let public_headers: Vec<String> = hdrs_of[name].clone();
        let mut attrs: IndexMap<String, AttrValue> = IndexMap::new();
        let included_paths: Vec<String> = included.iter().map(|s| s.path.clone()).collect();
        let textual = textual_includes(src, directory, &included_paths);
        // Public interface: the installed headers.  The directory's other
        // headers are private: they compile with the sources (`srcs`) and
        // never reach a consumer, which also keeps their names from colliding
        // with anything the consumer includes.
        let in_arms: Vec<String> = arms.values().flatten().cloned().collect();
        let srcs_all: Vec<String> = {
            let mut all: IndexSet<String> = srcs.iter().chain(generated.iter()).cloned().collect();
            let mut with_arms: Vec<String> = srcs.clone();
            with_arms.extend(in_arms.iter().cloned());
            all.extend(directory_generated_headers(&with_arms, state));
            sort_by_label(all.into_iter().collect())
        };
        attrs.insert("srcs".to_string(), srcs_value(&srcs_all, &arms, Some(&mut *package)));
        if !textual.is_empty() && !directory.is_empty() {
            attrs.insert("textual_hdrs".to_string(), AttrValue::from(textual.clone()));
        } else if !textual.is_empty() {
            // the top-level headers come with CONFIG_HEADERS
            root_textual(package, &textual, notes);
        }
        if let Some((private_dirs, public_under)) = private_of.get(name) {
            let private_lib = format!("{name}_private_headers");
            let mut rule = Rule::new("cc_library", private_lib.clone());
            rule.attrs.insert(
                "hdrs".to_string(),
                AttrValue::Raw(headers_glob(
                    header_patterns(src, private_dirs, ".h"),
                    public_under,
                    "    ",
                )),
            );
            // The module's own test packages (tests/, as the overlays lay them out)
            // include private headers as upstream's -I$(top_srcdir)/lib lets them.
            rule.attrs
                .insert("includes".to_string(), AttrValue::from(private_dirs.clone()));
            rule.attrs
                .insert("visibility".to_string(), AttrValue::from(vec!["//:__subpackages__"]));
            rule.comments.push(format!(
                "{makefile_name}: the headers of {} that are not installed.  Targets of this project that include \
                 them depend on it, as automake's -I lets them.",
                library.archive
            ));
            rule.load_from = Some("@rules_cc//cc:cc_library.bzl".to_string());
            package.after.push(Statement::Rule(rule));
            deps.push(format!(":{private_lib}"));
        }
        let companions: Vec<String> = state
            .private_header_libs
            .iter()
            .filter(|(lib, p)| deps.contains(*lib) && !deps.contains(*p))
            .map(|(_, p)| p.clone())
            .collect();
        deps.extend(companions);
        if !public_headers.is_empty() {
            let mut hdrs = public_headers.clone();
            hdrs.sort();
            attrs.insert("hdrs".to_string(), AttrValue::from(hdrs));
        }
        let mut include_dirs: BTreeSet<String> = public_headers.iter().map(|h| dirname_or_dot(h)).collect();
        if !directory.is_empty() {
            include_dirs.insert(directory.clone());
        }
        if !include_dirs.is_empty() {
            attrs.insert("includes".to_string(), AttrValue::strings(include_dirs));
        }
        let (defines, flag_copts, standards, flag_includes, copt_arms, define_arms, include_arms) =
            preprocessor_flags(mk, &e.canonical, directory, notes, state, decisions)?;
        record_makefile_standards(&standards, state);
        deps = gnulib_deps(state, &deps, directory, &flag_includes, true, Some(&linked_gnulib));
        let (include_deps, flag_includes) =
            include_dir_deps(package, &flag_includes, src, &mut exports, notes, directory);
        extend_missing(&mut deps, include_deps);
        if !flag_includes.is_empty() || !gen_includes.is_empty() || !include_arms.is_empty() {
            let mut merged: BTreeSet<String> = strings(attrs.get("includes"))
                .expect("includes is a list")
                .into_iter()
                .collect();
            merged.extend(flag_includes.iter().cloned());
            merged.extend(gen_includes.iter().cloned());
            let merged: Vec<String> = merged.into_iter().collect();
            attrs.insert("includes".to_string(), includes_value(&merged, &include_arms));
        }
        let public_includes = includes_of(src, &public_headers);
        let (mut public_deps, implementation_deps) =
            split_deps(&sort_by_label(deps.clone()), &exports, &public_includes);
        // The arms split the same way: a registry library in an option's arm is an
        // implementation detail there unless a public header includes one of its headers.
        let mut public_arms: Arms = IndexMap::new();
        let mut implementation_arms: Arms = IndexMap::new();
        for (arm_label, arm_deps) in &dep_arms {
            let (arm_public, arm_private) = split_deps(&sort_by_label(arm_deps.clone()), &exports, &public_includes);
            if !arm_public.is_empty() {
                public_arms.insert(arm_label.clone(), arm_public);
            }
            if !arm_private.is_empty() {
                implementation_arms.insert(arm_label.clone(), arm_private);
            }
        }
        if let Some(include_prefix) = truthy(library.include_prefix.as_deref())
            && !public_headers.is_empty()
        {
            // The installed headers under their install subdirectory, as consumers include
            // them (`<readline/readline.h>`); the library's own sources keep the bare names.
            let prefixed = format!("{name}_prefixed_headers");
            let mut hdrs = public_headers.clone();
            hdrs.sort();
            let mut rule = Rule::new("cc_library", prefixed.clone());
            rule.attrs.insert("hdrs".to_string(), AttrValue::from(hdrs));
            rule.attrs
                .insert("include_prefix".to_string(), AttrValue::from(include_prefix));
            rule.attrs
                .insert("visibility".to_string(), AttrValue::from(vec!["//visibility:public"]));
            rule.comments.push(format!(
                "{makefile_name}: the headers {} installs under $(includedir)/{include_prefix}, as `#include \
                 <{include_prefix}/...>`.",
                library.archive
            ));
            rule.load_from = Some("@rules_cc//cc:cc_library.bzl".to_string());
            package.after.push(Statement::Rule(rule));
            public_deps.push(format!(":{prefixed}"));
        }
        attrs.insert(
            "copts".to_string(),
            AttrValue::Raw(copts_value(&flag_copts, &copt_arms)),
        );
        let mut all_defines = vec!["HAVE_CONFIG_H".to_string()];
        all_defines.extend(defines.iter().cloned());
        attrs.insert("local_defines".to_string(), defines_value(&all_defines, &define_arms));
        attrs.extend(public(library.installed));
        attrs.extend(template_var_toolchains(&defines, &define_arms, state));
        if !public_deps.is_empty() || !public_arms.is_empty() {
            attrs.insert("deps".to_string(), deps_value(&public_deps, &public_arms));
        }
        if !implementation_deps.is_empty() || !implementation_arms.is_empty() {
            attrs.insert(
                "implementation_deps".to_string(),
                deps_value(&implementation_deps, &implementation_arms),
            );
        }
        if !linkopts.is_empty() {
            attrs.insert("linkopts".to_string(), AttrValue::from(linkopts.clone()));
        }
        if let Some(gate) = gates.get(name) {
            attrs.insert(
                "target_compatible_with".to_string(),
                AttrValue::Raw(compatible_with([gate], true)),
            );
        }
        let shared = library.archive.ends_with(".la") && library.installed;
        if shared {
            // The cc_shared_library below writes lib<name>.so; the cc_library
            // must not write its own copy of that file (rules_cc builds one
            // for a cc_library unless it is linkstatic).
            attrs.insert("linkstatic".to_string(), AttrValue::Bool(true));
        }
        let mut rule = Rule::new("cc_library", name);
        rule.attrs = attrs;
        rule.comments.push(format!("{makefile_name}: {}.", library.archive));
        rule.load_from = Some("@rules_cc//cc:cc_library.bzl".to_string());
        package.after.push(Statement::Rule(rule));
        if shared {
            // A libtool library that gets installed is a shared library (a
            // `-module` one a plugin); cc_shared_library wraps the cc_library.
            let mut flags: Vec<String> = mk
                .variables
                .get(&format!("{}_LDFLAGS", e.canonical))
                .cloned()
                .unwrap_or_default();
            flags.extend(mk.variables.get("AM_LDFLAGS").cloned().unwrap_or_default());
            let ldflags = expand_make_vars(&flags, mk, 0);
            let module = ldflags.iter().any(|f| f == "-module");
            // Without `-no-undefined` in its LDFLAGS, libtool lets the library reference symbols
            // its users provide (flex's libfl.la: libmain.c's main() calls the scanner's
            // yylex()): on darwin it links the dylib with `-undefined dynamic_lookup`, which
            // the linker otherwise rejects (Linux allows an undefined symbol in a shared
            // object), and on Windows, where a DLL cannot have one, it builds no shared
            // library at all ("undefined symbols not allowed ... building static only").
            let no_undefined = ldflags.iter().any(|f| f == "-no-undefined");
            let stem = &library.archive[..library.archive.len() - ".la".len()];
            let windows_stem = if stem.starts_with("lib") && !module {
                &stem[3..]
            } else {
                stem
            };
            let shared_name = dict_literal(
                &IndexMap::from([
                    // a bare name lands in the package directory: keep the subdirectory
                    (
                        "@platforms//os:windows".to_string(),
                        format!("{prefix}{windows_stem}.dll"),
                    ),
                    (
                        "@platforms//os:macos".to_string(),
                        if module {
                            format!("{prefix}{stem}.so")
                        } else {
                            format!("{prefix}{stem}.dylib")
                        },
                    ),
                    (lower::DEFAULT_ARM.to_string(), format!("{prefix}{stem}.so")),
                ]),
                "    ",
            );
            let mut shared_attrs: IndexMap<String, AttrValue> = IndexMap::new();
            shared_attrs.insert(
                "shared_lib_name".to_string(),
                AttrValue::Raw(Raw::new(format!("select({shared_name})"))),
            );
            shared_attrs.insert("deps".to_string(), AttrValue::from(vec![format!(":{name}")]));
            let mut shared_comments = vec![format!(
                "{makefile_name}: {} is a libtool {}: the shared object automake installs.",
                library.archive,
                if module { "module" } else { "library" }
            )];
            if !no_undefined {
                shared_attrs.insert(
                    "user_link_flags".to_string(),
                    AttrValue::Raw(Raw::new(
                        "select({\n        \"@platforms//os:macos\": [\"-Wl,-undefined,dynamic_lookup\"],\n        \
                         \"//conditions:default\": [],\n    })",
                    )),
                );
                shared_attrs.insert(
                    "target_compatible_with".to_string(),
                    AttrValue::Raw(Raw::new(
                        "select({\n        \"@platforms//os:windows\": [\"@platforms//:incompatible\"],\n        \
                         \"//conditions:default\": [],\n    })",
                    )),
                );
                shared_comments.push(
                    "No `-no-undefined` in its LDFLAGS: as libtool, the library may reference symbols its users \
                     provide, linked with `-undefined dynamic_lookup` on macOS and not built as a DLL on Windows \
                     (static only there)."
                        .to_string(),
                );
            }
            shared_attrs.insert("visibility".to_string(), AttrValue::from(vec!["//visibility:public"]));
            let mut rule = Rule::new("cc_shared_library", format!("{name}_shared"));
            rule.attrs = shared_attrs;
            rule.comments = shared_comments;
            rule.load_from = Some("@rules_cc//cc:cc_shared_library.bzl".to_string());
            package.after.push(Statement::Rule(rule));
        }
        if let Some(alias) = truthy(e.alias.as_deref()) {
            let mut rule = Rule::new("alias", alias);
            rule.attrs
                .insert("actual".to_string(), AttrValue::from(format!(":{name}")));
            rule.attrs.extend(public(library.installed));
            rule.comments.push(format!(
                "{} under its archive name: a program takes `{}`, and rules_cc names the output of `{name}` {}.a.",
                library.archive,
                name.replacen("lib/", "", 1),
                library
                    .archive
                    .rsplit_once('.')
                    .map(|(stem, _)| stem)
                    .unwrap_or(&library.archive)
            ));
            package.after.push(Statement::Rule(rule));
        }
        // `@mpfr//:mpfr` for `src/mpfr`: the registry's modules name the library
        // after the module at the root; an alias keeps that address when free.
        let bare = name.rsplit('/').next().unwrap_or(name).to_string();
        rule_names.extend(package.after[scanned..].iter().filter_map(|item| match item {
            Statement::Rule(rule) => Some(rule.name.clone()),
            _ => None,
        }));
        scanned = package.after.len();
        if name.contains('/') && !rule_names.contains(&bare) && !taken.contains(&bare) {
            taken.insert(bare.clone());
            let mut rule = Rule::new("alias", bare.clone());
            rule.attrs
                .insert("actual".to_string(), AttrValue::from(format!(":{name}")));
            rule.attrs.extend(public(library.installed));
            rule.comments.push(format!(
                "{bare} at the root, as the registry addresses a module's library."
            ));
            package.after.push(Statement::Rule(rule));
        }
    }
    for (directory, _makefile, text, mk) in &tree {
        if !mk.programs.is_empty() {
            let prefix = if directory.is_empty() {
                String::new()
            } else {
                format!("{directory}/")
            };
            programs(
                package,
                mk,
                decisions,
                state,
                notes,
                text,
                src,
                &prefix,
                Some(&libraries),
            )?;
        }
    }
    for (directory, gate) in &directory_gates {
        gate_directory(package, directory, gate);
    }
    generated_include_headers(package, state);
    convenience_aliases(package);
    Ok(())
}

/// The `subdir:<dir>` decisions over the directories of the tree, which one package holds: a
/// directory make enters only sometimes (BIND's `SUBDIRS = ... @PKCS11_TOOLS@`, `pkcs11` under
/// `--enable-native-pkcs11`) is left out of the tree (NEVER), or its targets build under the
/// decision's labels or are tagged manual; the directories below it follow.  Returns the gates
/// of the directories kept.
fn directory_gates(
    tree: &mut Vec<TreeEntry>,
    decisions: &mut dec::Decisions,
    notes: &mut Vec<String>,
) -> Result<Vec<(String, SubdirGate)>, DecisionError> {
    let mut gates: Vec<(String, SubdirGate)> = Vec::new();
    let mut never: Vec<String> = Vec::new();
    let directories: Vec<String> = tree.iter().map(|entry| entry.0.clone()).collect();
    for directory in directories.iter().filter(|directory| !directory.is_empty()) {
        let key = format!("subdir:{directory}");
        let Some(decision) = decisions.optional(&key, "subdir")? else {
            continue;
        };
        if decision.never() {
            notes.push(format!("{directory}/: not converted ({key} is NEVER)"));
            never.push(directory.clone());
        } else if decision.manual() {
            notes.push(format!(
                "{directory}/: its targets are defined but tagged manual ({key} is MANUAL)"
            ));
            gates.push((
                directory.clone(),
                SubdirGate {
                    compatible_with: None,
                    manual_reason: Some(format!("{key} is MANUAL")),
                },
            ));
        } else if let Some(platforms) = decision.platforms.as_ref().filter(|p| !p.is_empty()) {
            notes.push(format!(
                "{directory}/: its targets build under {} only ({key})",
                platforms.join(", ")
            ));
            gates.push((
                directory.clone(),
                SubdirGate {
                    compatible_with: Some(compatible_with(platforms, true)),
                    manual_reason: None,
                },
            ));
        }
    }
    tree.retain(|entry| !never.iter().any(|directory| within(&entry.0, directory)));
    // The nearest decision wins for a directory below two of them.
    gates.sort_by_key(|(directory, _)| std::cmp::Reverse(directory.len()));
    Ok(gates)
}

/// The headers a recipe or a `generated:` decision writes under a `-I` directory (BIND's
/// `lib/dns/include/dns/enumtype.h`, which gen writes) join that directory's header library
/// (`include_dir_deps`): its glob sees the tree only, and every target that includes through
/// the directory needs them, not just the one whose Makefile writes them.
fn generated_include_headers(package: &mut Package, state: &ProjectState) {
    let generated: Vec<&String> = state.generated_dir_headers.values().flatten().collect();
    if generated.is_empty() {
        return;
    }
    for statement in &mut package.after {
        let Statement::Rule(rule) = statement else {
            continue;
        };
        if rule.kind != "cc_library" || !rule.name.ends_with("_includes") {
            continue;
        }
        let Some(AttrValue::List(includes)) = rule.attrs.get("includes") else {
            continue;
        };
        let [AttrValue::Str(directory)] = includes.as_slice() else {
            continue;
        };
        let mut below: Vec<String> = generated
            .iter()
            .filter(|header| within(&os_path_dirname(header), directory))
            .map(|header| format!("\"{header}\""))
            .collect();
        below.sort();
        below.dedup();
        let Some(AttrValue::Raw(hdrs)) = rule.attrs.get("hdrs") else {
            continue;
        };
        if below.is_empty() || below.iter().all(|header| hdrs.text.contains(header.as_str())) {
            continue;
        }
        let text = format!("{} + [{}]", hdrs.text, below.join(", "));
        rule.attrs.insert("hdrs".to_string(), AttrValue::Raw(Raw::new(text)));
    }
}

/// Whether `path` is `directory` or lies below it.
fn within(path: &str, directory: &str) -> bool {
    path.strip_prefix(directory)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Apply a directory's gate to the C/C++ rules it holds (named `<directory>/...`), where a rule
/// has no `target_compatible_with` of its own.
fn gate_directory(package: &mut Package, directory: &str, gate: &SubdirGate) {
    for statement in &mut package.after {
        let Statement::Rule(rule) = statement else {
            continue;
        };
        let below = rule
            .name
            .rsplit_once('/')
            .is_some_and(|(parent, _)| within(parent, directory));
        if !below || !GATED_RULE_KINDS.contains(&rule.kind.as_str()) {
            continue;
        }
        if gate.manual_reason.is_some() {
            let mut tags = strings(rule.attrs.get("tags")).expect("a rule's tags is a list");
            if !tags.iter().any(|tag| tag == "manual") {
                tags.push("manual".to_string());
                rule.attrs.insert("tags".to_string(), AttrValue::strings(tags));
            }
        } else if let Some(compatible) = &gate.compatible_with
            && !rule.attrs.contains_key("target_compatible_with")
            && !strings(rule.attrs.get("tags")).is_ok_and(|tags| tags.iter().any(|tag| tag == "manual"))
        {
            rule.attrs
                .insert("target_compatible_with".to_string(), AttrValue::Raw(compatible.clone()));
        }
    }
}

/// `deps` with each gnulib library and its private headers added, or removed, by whether the
/// Makefile puts gnulib's headers on the target's include path: `-I` for the gnulib directory,
/// the target's own directory being under it, or the archive on its own LIBADD / LDADD line.
/// With `fallback`, a Makefile that spells no `-I` at all is taken to reach them, as the flags
/// may be configure's (with one gnulib library; several would double every symbol).  Otherwise
/// the target is built without gnulib, as upstream builds it, and a link-order edge to the
/// archive (a program's LDADD lists libgnu.a after this archive) is dropped too: a dependency
/// carries headers, and grub's libgrubgcry.a does not compile with gnulib's stdlib.h ahead of
/// its libc wrappers'.  The link order follows from the archives that do use gnulib.  `linked`
/// names the gnulib libraries the target's own LIBADD / LDADD listed, when the caller has since
/// added link-order edges to `deps` (an archive listed after libgnu.a is not thereby linking it).
pub(crate) fn gnulib_deps(
    state: &ProjectState,
    deps: &[String],
    directory: &str,
    flag_includes: &[String],
    fallback: bool,
    linked: Option<&IndexSet<String>>,
) -> Vec<String> {
    let mut out: Vec<String> = deps.to_vec();
    for lib in &state.gnulib_libraries {
        let linked_here = match linked {
            Some(linked) => linked.contains(&lib.label),
            None => deps.contains(&lib.label),
        };
        let on_path = flag_includes.contains(&lib.directory)
            || directory == lib.directory
            || directory.starts_with(&format!("{}/", lib.directory));
        let assumed = fallback && flag_includes.is_empty() && state.gnulib_libraries.len() == 1;
        if !(linked_here || on_path || assumed) {
            out.retain(|d| *d != lib.label && *d != lib.private_headers_label);
            continue;
        }
        if !out.contains(&lib.label) {
            out.push(lib.label.clone());
        }
        // The gnulib library's private headers too (coreutils' src/cksum_avx2.c includes system.h,
        // which includes lib/attribute.h).
        if !out.contains(&lib.private_headers_label) {
            out.push(lib.private_headers_label.clone());
        }
    }
    out
}

/// A Makefile's `-I<dir>` directories as dependencies: for a source directory that holds
/// headers, a `cc_library` of those headers with the directory as its include path (one per
/// directory, shared; an existing library serving the directory is reused), so the headers are
/// declared for the sandbox and the directory is private to the targets that asked for it
/// (`implementation_deps` of a library) rather than exported through `includes` to everything
/// that links it.  Returns (dependency labels, the directories left for `includes`: the root,
/// generated directories, directories without headers).
pub(crate) fn include_dir_deps(
    package: &mut Package,
    dirs: &[String],
    src: &Path,
    exports: &mut Exports,
    _notes: &mut Vec<String>,
    makefile_dir: &str,
) -> (Vec<String>, Vec<String>) {
    let mut deps: Vec<String> = Vec::new();
    let mut remaining: Vec<String> = Vec::new();
    for directory in dirs {
        if directory == "." && !makefile_dir.is_empty() {
            // A subdirectory's Makefile.am with -I$(top_srcdir) (ppp's plugins include
            // <pppd/pppd.h>): the tree's headers by their repository paths, which
            // `includes = ["."]` cannot say at the root; one shared library serves them.
            let name = "top_srcdir_headers";
            if !rules(&package.after).any(|r| r.name == name) {
                let mut rule = Rule::new("cc_library", name);
                rule.attrs.insert(
                    "hdrs".to_string(),
                    AttrValue::Raw(headers_glob(
                        header_patterns(src, ["."], ".h"),
                        Vec::<String>::new(),
                        "    ",
                    )),
                );
                rule.attrs
                    .insert("strip_include_prefix".to_string(), AttrValue::from("/"));
                rule.attrs
                    .insert("visibility".to_string(), AttrValue::from(vec!["//:__subpackages__"]));
                rule.comments.push(
                    "The tree's headers by repository path, for the Makefiles whose -I$(top_srcdir) lets their \
                     sources include <dir/header.h>."
                        .to_string(),
                );
                rule.load_from = Some("@rules_cc//cc:cc_library.bzl".to_string());
                package.after.push(Statement::Rule(rule));
            }
            if !deps.iter().any(|d| d == &format!(":{name}")) {
                deps.push(format!(":{name}"));
            }
            continue;
        }
        if directory == "." || !src.join(directory).is_dir() || rglob(&src.join(directory), ".h").is_empty() {
            remaining.push(directory.clone());
            continue;
        }
        let wanted = AttrValue::from(vec![directory.clone()]);
        let existing_name: Option<String> = rules(&package.after)
            .find(|r| {
                r.kind == "cc_library"
                    && r.attrs.contains_key("hdrs")
                    && r.attrs.get("includes") == Some(&wanted)
                    && !r.attrs.contains_key("include_prefix")
            })
            .map(|r| r.name.clone());
        let existing_name = match existing_name {
            Some(name) => name,
            None => {
                let name = format!("{}_includes", slug(directory));
                let mut rule = Rule::new("cc_library", name.clone());
                rule.attrs.insert(
                    "hdrs".to_string(),
                    AttrValue::Raw(headers_glob(
                        header_patterns(src, [directory.as_str()], ".h"),
                        Vec::<String>::new(),
                        "    ",
                    )),
                );
                rule.attrs
                    .insert("includes".to_string(), AttrValue::from(vec![directory.clone()]));
                rule.attrs
                    .insert("visibility".to_string(), AttrValue::from(vec!["//:__subpackages__"]));
                rule.comments.push(format!(
                    "The headers under {directory}/, which the Makefiles' -I$(top_srcdir)/{directory} put on the \
                     include path of the targets that depend on this."
                ));
                rule.load_from = Some("@rules_cc//cc:cc_library.bzl".to_string());
                package.after.push(Statement::Rule(rule));
                exports.insert(
                    format!(":{name}"),
                    rglob(&src.join(directory), ".h")
                        .into_iter()
                        .map(|h| path_name(&h))
                        .collect(),
                );
                name
            }
        };
        if !deps.iter().any(|d| d == &format!(":{existing_name}")) {
            deps.push(format!(":{existing_name}"));
        }
    }
    (deps, remaining)
}

/// For each archive of the tree, the archives every LDADD / LIBADD line lists after it: the
/// dependencies that keep a static link in the order the Makefiles use.  An edge that would
/// close a cycle (two lines in opposite orders) is not added.  Where the later archive's sources
/// use the earlier one (its headers, or a function it defines) and not the reverse
/// (`uses(user, provider)`), the order on the line is not the dependency (BIND's `${DNSLIBS}
/// ${IRSLIBS}`: libirs calls libdns, and the program has pulled what it needs from libdns
/// already): the edge goes the way the use does.  Two archives that use each other keep the
/// line's order (bash's `-lglob -lsh`: lib/sh includes glob's headers, lib/glob calls lib/sh).
pub(crate) fn link_order_edges(
    tree: &[TreeEntry],
    libraries: &Libraries,
    uses: &dyn Fn(&str, &str) -> bool,
) -> IndexMap<String, Vec<String>> {
    let mut edges: IndexMap<String, Vec<String>> = IndexMap::new();

    fn reaches(edges: &IndexMap<String, Vec<String>>, start: &str, goal: &str, seen: &mut IndexSet<String>) -> bool {
        if start == goal {
            return true;
        }
        seen.insert(start.to_string());
        if let Some(next) = edges.get(start) {
            for n in next {
                if !seen.contains(n) && reaches(edges, n, goal, seen) {
                    return true;
                }
            }
        }
        false
    }

    for (_directory, _makefile, _text, mk) in tree {
        let mut lines: Vec<Vec<String>> = mk
            .programs
            .values()
            .map(|p| {
                if p.ldadd.is_empty() {
                    mk.variables.get("LDADD").cloned().unwrap_or_default()
                } else {
                    p.ldadd.clone()
                }
            })
            .collect();
        lines.extend(mk.libraries.values().map(|lib| lib.libadd.clone()));
        for items in lines {
            let mut labels: Vec<String> = Vec::new();
            for item in expand_make_vars(&items, mk, 0) {
                if let Some(m) = LIBRARY_RE.captures(&item)
                    && let Some(archive) = m.get(2)
                    && let Some(label) = libraries.get(archive.as_str())
                    && !labels.contains(label)
                {
                    labels.push(label.clone());
                }
            }
            for (i, before) in labels.iter().enumerate() {
                for after in &labels[i + 1..] {
                    let (before, after) = if uses(after, before) && !uses(before, after) {
                        (after, before)
                    } else {
                        (before, after)
                    };
                    let known = edges.get(before).is_some_and(|next| next.contains(after));
                    if !known && !reaches(&edges, after, before, &mut IndexSet::new()) {
                        edges.entry(before.clone()).or_default().push(after.clone());
                    }
                }
            }
        }
    }
    edges
}

static INCLUDE_DIRECTIVE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^\s*#\s*include\s*[<"]([^>"]+)[>"]"#).expect("a valid pattern"));

/// A `*_HEADERS` entry as a path from the project root (`$(top_srcdir)/include/x.h`,
/// `../include/x.h`, `x.h`), or None when make would have to expand it.
pub(crate) fn header_path(path: &str, directory: &str) -> Option<String> {
    let prefixes: [(&str, &str); 4] = [
        ("$(top_srcdir)/", ""),
        ("$(top_builddir)/", ""),
        ("$(srcdir)/", directory),
        ("$(builddir)/", directory),
    ];
    let mut joined: Option<String> = None;
    for (variable, base) in prefixes {
        if let Some(rest) = path.strip_prefix(variable) {
            joined = Some(os_path_join(base, rest));
            break;
        }
    }
    let path = joined.unwrap_or_else(|| os_path_join(directory, path));
    if path.contains("$(") {
        return None;
    }
    let path = normpath(&path);
    if path.starts_with("..") { None } else { Some(path) }
}

/// The headers a Makefile.am installs, as paths from the project root, that exist.
pub(crate) fn installed_headers(mk: &Makefile, directory: &str, src: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for header in &mk.installed_headers {
        if header.condition.is_some() || !has_suffix(&header.path, &[".h", ".hh", ".hpp", ".hxx"]) {
            continue;
        }
        if let Some(path) = header_path(&header.path, directory)
            && !path.is_empty()
            && src.join(&path).is_file()
            && !out.contains(&path)
        {
            out.push(path);
        }
    }
    out
}

/// A function definition's name: a line that starts at the left margin, is no statement or
/// prototype (no `;`), and holds `name (`.  Both `int f(void)` and the GNU style, where the name
/// starts its own line under the return type.
static DEFINITION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^(?:[A-Za-z_][\w \t\*]*[ \t\*])?([A-Za-z_]\w*)[ \t]*\([^;\n]*$").expect("a valid pattern")
});

/// The words C spells like a call at the left margin.
const NOT_FUNCTIONS: &[&str] = &["if", "while", "for", "switch", "return", "sizeof", "defined", "else"];

/// The text of the sources that exist, joined, line ends normalized.
pub(crate) fn sources_text(src: &Path, sources: &[String]) -> String {
    let mut out = String::new();
    for source in sources {
        let Ok(bytes) = std::fs::read(src.join(source)) else {
            continue;
        };
        out.push_str(
            &String::from_utf8_lossy(&bytes)
                .replace("\r\n", "\n")
                .replace('\r', "\n"),
        );
        out.push('\n');
    }
    out
}

/// The functions a library's sources define for others, read off their text (`DEFINITION_RE`),
/// `static` ones left out (the word on the line, or alone with the return type on the line
/// before): more names than there are, never fewer, which errs towards the order the Makefiles
/// link in.
pub(crate) fn defined_functions(text: &str) -> IndexSet<String> {
    let mut out: IndexSet<String> = IndexSet::new();
    let mut previous = "";
    for line in text.lines() {
        if let Some(m) = DEFINITION_RE.captures(line)
            && !NOT_FUNCTIONS.contains(&&m[1])
            && !line.starts_with("static")
            && !(m.get(1).is_some_and(|name| name.start() == 0) && previous.starts_with("static"))
        {
            out.insert(m[1].to_string());
        }
        previous = line;
    }
    out
}

/// Whether `text` calls one of `functions`: the name as a word, then `(`.
pub(crate) fn calls_any(text: &str, functions: &IndexSet<String>) -> bool {
    static CALL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b([A-Za-z_]\w*)[ \t]*\(").expect("a valid pattern"));
    CALL_RE.captures_iter(text).any(|m| functions.contains(&m[1]))
}

/// What a set of public headers `#include`: each name as written and its basename.
pub(crate) fn includes_of(src: &Path, headers: &[String]) -> IndexSet<String> {
    let mut names: IndexSet<String> = IndexSet::new();
    for header in headers {
        let file = src.join(header);
        if !file.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        for m in INCLUDE_DIRECTIVE_RE.captures_iter(&text) {
            let included = m[1].to_string();
            let name = path_name(&included);
            names.insert(included);
            names.insert(name);
        }
    }
    names
}

/// The one select() arm a condition over a configure option holds in (its default arm
/// false), or None for an unconditional one, or one no select() expresses.
pub(crate) fn option_arm(cond: Option<&Cond>, state: &mut ProjectState) -> Option<String> {
    let cond = cond?;
    if *cond == Cond::TRUE {
        return None;
    }
    let arms = lower::flag_arms(cond, state, &[])?;
    // NOTE(port): the Python indexes `arms[DEFAULT_ARM]`, a KeyError if the default arm were
    // missing; `flag_arms` always provides it, so a missing one reads as "not FALSE" here.
    if arms.len() == 2 && arms.get(lower::DEFAULT_ARM) == Some(&Cond::FALSE) {
        let label = arms
            .keys()
            .find(|l| l.as_str() != lower::DEFAULT_ARM)
            .expect("two arms, one of them the default");
        if arms[label] == Cond::TRUE {
            return Some(label.clone());
        }
    }
    None
}

/// `label` unless it is a negated conditional's complement (`!<label>`), which is no single
/// arm here: a library gated on it is a decision.
pub(crate) fn single_arm_label(label: Option<String>) -> Option<String> {
    label.filter(|l| !l.starts_with('!') && !l.contains(','))
}

/// Whether an automake conditional holds here (`resolve_conditional`): `Holds` and `Never` are
/// the Python's `True` and `False`, `Unsettled` the reason it cannot be settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The conditional always holds here.
    Holds,
    /// The conditional never holds here.
    Never,
    /// Why the conditional cannot be settled to a constant.
    Unsettled(String),
}

/// Whether an automake conditional holds here, and the one select() arm it holds in otherwise.
///
/// The verdict is `Holds` / `Never` when an `am_conditional:` decision says so (ALWAYS / NEVER) or
/// the condition lowers to a constant without a configure option in it; otherwise the reason it
/// cannot be settled (`Unsettled`), with the arm label: a decided select, or the arm a condition
/// over one configure option or the host OS lowers to (None when there is no single arm; see
/// `single_arm_label`).  The arm is None with a `Holds` / `Never` verdict.
pub fn resolve_conditional(
    cond: &str,
    state: &mut ProjectState,
    decisions: &mut dec::Decisions,
) -> Result<(Verdict, Option<String>), DecisionError> {
    if let Some(decision) = am_decision(cond, decisions)? {
        if decision.always() {
            return Ok((Verdict::Holds, None));
        }
        if decision.never() {
            return Ok((Verdict::Never, None));
        }
        return Ok((
            Verdict::Unsettled(format!("am_conditional:{cond} is a select() arm")),
            single_arm_label(decision.arm),
        ));
    }
    let Some(lowered) = am_condition(cond, state) else {
        return Ok((Verdict::Unsettled(format!("am_conditional:{cond} undecided")), None));
    };
    let arms = am_arms(&lowered, state);
    if let Some(arms) = &arms
        && !arms.is_empty()
    {
        if arms.values().all(|c| *c == Cond::TRUE) {
            return Ok((Verdict::Holds, None));
        }
        if arms.values().all(|c| *c == Cond::FALSE) {
            return Ok((Verdict::Never, None));
        }
    }
    Ok((
        Verdict::Unsettled(format!("{cond} depends on a configure option or a probe")),
        single_arm_label(single_arm(arms.as_ref())),
    ))
}

/// A target's linkopts: the list, plus one `select()` per conditional whose options apply in
/// one arm.
pub(crate) fn linkopts_value(linkopts: &[String], arms: &Arms) -> AttrValue {
    if arms.is_empty() {
        return AttrValue::from(linkopts.to_vec());
    }
    let list = |words: &[String]| words.to_vec();
    AttrValue::Raw(Raw::new(format!(
        "{} + {}",
        list_literal(linkopts, "    "),
        arm_selects(arms, &list).join(" + ")
    )))
}

/// `deps` and `implementation_deps` of a cc_library: a dependency whose headers one of
/// the library's public headers includes stays a dep (consumers need it to compile); one
/// the sources alone use becomes an implementation dep, so its headers do not reach
/// consumers.  A dependency whose headers are unknown (one a decision named) stays a dep.
pub(crate) fn split_deps(
    deps: &[String],
    exports: &Exports,
    public_includes: &IndexSet<String>,
) -> (Vec<String>, Vec<String>) {
    let mut public_deps: Vec<String> = Vec::new();
    let mut private_deps: Vec<String> = Vec::new();
    for dep in deps {
        let mut exported: Option<IndexSet<String>> = exports.get(dep).cloned();
        if exported.is_none() && dep.starts_with('@') {
            // A registry library (`@xz//:lzma`): its headers are the table's (`mpfr.h` for
            // `@mpfr//:mpfr`), plus the names the label suggests for one the table has no
            // headers for.  It stays an implementation detail unless a public header includes
            // one, so that its own include directories (xz publishes a config.h) come after the
            // project's.
            let (module, target) = dep[1..].split_once("//").unwrap_or((&dep[1..], ""));
            let target = target.rsplit(':').next().unwrap_or(target);
            let mut names = registry_libraries::headers_of_label(dep);
            names.insert(format!("{target}.h"));
            names.insert(format!("{module}.h"));
            names.insert(format!("{module}/{module}.h"));
            names.insert(format!("{target}/{target}.h"));
            exported = Some(names);
        }
        if let Some(names) = &exported
            && dep == &format!(":{CONFIG_HEADERS}")
        {
            // The config headers library also globs the root's other headers (TOP_HEADERS), which
            // a public header may include; only the configuration headers themselves make it
            // public, or a consumer's `"config.h"` finds this project's first (libpcap's reached
            // ppp's plugins through -iquote ahead of their own).
            exported = Some(
                names
                    .iter()
                    .filter(|e| path_name(e).contains("config") || e.ends_with("conf.h"))
                    .cloned()
                    .collect(),
            );
        }
        let is_public = match &exported {
            None => true,
            Some(names) => {
                names.iter().any(|e| public_includes.contains(e))
                    || names.iter().any(|e| public_includes.contains(&path_name(e)))
            }
        };
        if is_public {
            public_deps.push(dep.clone());
        } else {
            private_deps.push(dep.clone());
        }
    }
    (public_deps, private_deps)
}

/// `grep` for `src/grep`, `gpiod` for `lib/gpiod`: a top-level alias for
/// every program and library of a subdirectory whose base name is free.
pub(crate) fn convenience_aliases(package: &mut Package) {
    let mut taken: IndexSet<String> = rules(&package.after).map(|r| r.name.clone()).collect();
    taken.extend(package.targets.iter().map(|t| t.name.clone()));
    let mut candidates: IndexMap<String, Vec<String>> = IndexMap::new();
    for kind in ["cc_binary", "cc_library"] {
        // programs first: `grep` means the program
        for rule in rules(&package.after) {
            if rule.kind == kind && rule.name.contains('/') {
                let base = rule.name.rsplit('/').next().unwrap_or(&rule.name).to_string();
                candidates.entry(base).or_default().push(rule.name.clone());
            }
        }
    }
    let internal = [
        "headers",
        "_private_headers",
        "_gnulib_conditional_srcs",
        "_gnulib_conditional_hdrs",
        "_gnulib_generated_hdrs",
        "_shared",
    ];
    for (base, names) in &candidates {
        if taken.contains(base) || names.len() != 1 || internal.iter().any(|suffix| base.ends_with(suffix)) {
            continue;
        }
        taken.insert(base.clone());
        // The alias is as visible as what it names: public for an installed library or program.
        let visibility = rules(&package.after)
            .find(|rule| rule.name == names[0])
            .expect("the candidate is a rule of the package")
            .attrs
            .get("visibility")
            .cloned();
        let mut rule = Rule::new("alias", base.clone());
        rule.attrs
            .insert("actual".to_string(), AttrValue::from(format!(":{}", names[0])));
        if let Some(visibility) = visibility {
            rule.attrs.insert("visibility".to_string(), visibility);
        }
        rule.comments.push(format!("Convenience alias for {}.", names[0]));
        package.after.push(Statement::Rule(rule));
    }
}

/// The programs of one Makefile.am as `cc_binary` targets: sources (conditional ones through
/// `am_conditional` decisions, yacc/lex ones through bison()/flex(), generated ones through
/// their recipes or `generated:` decisions, textually included .c files as textual_hdrs of the
/// directory's headers library), LDADD as deps, linkopts and the shared `autoconf_linkopts`,
/// DEFS and CPPFLAGS as local_defines and copts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn programs(
    package: &mut Package,
    mk: &Makefile,
    decisions: &mut dec::Decisions,
    state: &mut ProjectState,
    notes: &mut Vec<String>,
    am_text: &str,
    src: &Path,
    prefix: &str,
    libraries: Option<&Libraries>,
) -> Result<(), DecisionError> {
    let empty_libraries: Libraries = IndexMap::new();
    let libraries: &Libraries = libraries.filter(|l| !l.is_empty()).unwrap_or(&empty_libraries);
    let makefile_name = format!("{prefix}{}", mk.name());
    let mut link_vars_all: Vec<String> = Vec::new();
    let mut link_items_of: IndexMap<String, Vec<String>> = IndexMap::new();
    let default_ldadd: Vec<String> = mk.variables.get("LDADD").cloned().unwrap_or_default();
    for (canonical, program) in &mk.programs {
        let words: &Vec<String> = if program.ldadd.is_empty() {
            &default_ldadd
        } else {
            &program.ldadd
        };
        // A Makefile.in variable that is configure's substitution of itself (`TERMCAP_LIB =
        // @TERMCAP_LIB@`) is a link variable, as a Makefile.am's `$(X_LIB)`: kept as the
        // reference, which expansion would turn into a bare `@TERMCAP_LIB@` and lose.
        let kept: Vec<String> = words
            .iter()
            .filter(|w| {
                make_var_name(w).is_some_and(|n| mk.variables.get(&n).is_some_and(|v| *v == vec![format!("@{n}@")]))
            })
            .cloned()
            .collect();
        let rest: Vec<String> = words.iter().filter(|w| !kept.contains(w)).cloned().collect();
        let mut items = kept;
        items.extend(expand_make_vars(&rest, mk, 0));
        let vars = link_vars(&items, state);
        link_items_of.insert(canonical.clone(), items);
        let added: Vec<String> = vars.into_iter().filter(|v| !link_vars_all.contains(v)).collect();
        link_vars_all.extend(added);
    }
    if !link_vars_all.is_empty() {
        ensure_linkopts(package, &link_vars_all);
    }
    let mut headers_lib: Option<String> = None;
    if !prefix.is_empty() {
        let name = format!("{prefix}headers");
        let mut rule = Rule::new("cc_library", name.clone());
        rule.attrs.insert(
            "hdrs".to_string(),
            AttrValue::Raw(headers_glob(
                header_patterns(src, [prefix], ".h"),
                Vec::<String>::new(),
                "    ",
            )),
        );
        rule.attrs.insert(
            "includes".to_string(),
            AttrValue::from(vec![prefix.trim_end_matches('/').to_string()]),
        );
        if !config_deps(state).is_empty() {
            rule.attrs
                .insert("deps".to_string(), AttrValue::from(config_deps(state)));
        }
        rule.comments
            .push(format!("{makefile_name}: the headers next to the programs."));
        rule.load_from = Some("@rules_cc//cc:cc_library.bzl".to_string());
        package.after.push(Statement::Rule(rule));
        headers_lib = Some(name);
    }
    // the names of the rules in package.after, kept up to date below
    let mut rule_names: IndexSet<String> = IndexSet::new();
    let mut scanned = 0usize;
    for (canonical, program) in &mk.programs {
        let Some(mut build_attrs) =
            substituted_program_attrs(program, mk, state, decisions, notes, &makefile_name, prefix)?
        else {
            continue;
        };
        if program.default_sources {
            let first = program.sources.first().expect("a program with default sources has one");
            if !src.join(prefix).join(&first.path).is_file() {
                notes.push(format!(
                    "{makefile_name}: {} has no _SOURCES and automake's default {} does not exist; no target emitted",
                    program.name, first.path
                ));
                continue;
            }
        }
        let mut included: Vec<Source> = program
            .sources
            .iter()
            .filter(|s| s.condition.is_none() && !s.extra && has_suffix(&s.path, &COMPILED_SUFFIXES))
            .cloned()
            .collect();
        for s in &program.sources {
            if s.extra && s.condition.is_none() {
                notes.push(format!(
                    "{makefile_name}: {}: EXTRA_{}_SOURCES, compiled only through a substituted object list; left out",
                    s.path, program.name
                ));
            }
        }
        let mut comments = vec![format!("{makefile_name}: {}.", program.name)];
        // `if COND_GRUB_MOUNT` / `bin_PROGRAMS += grub-mount`: a program listed under a conditional
        // alone exists only when the conditional holds, whatever its sources' own conditions.
        let mut gate: Option<String> = None;
        let program_conds: Vec<String> = mk
            .conditional_variables
            .iter()
            .filter(|(var, _)| var.ends_with("_PROGRAMS"))
            .flat_map(|(_, entries)| entries.iter())
            .filter(|(word, _)| *word == program.name)
            .map(|(_, c)| c.clone())
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        let listed_plain = mk
            .variables
            .iter()
            .any(|(var, words)| var.ends_with("_PROGRAMS") && words.contains(&program.name));
        if !program_conds.is_empty() && !listed_plain && !build_attrs.contains_key("target_compatible_with") {
            if program_conds.len() > 1 {
                notes.push(format!(
                    "{makefile_name}: {} is listed under {} conditionals ({}); built unconditionally",
                    program.name,
                    program_conds.len(),
                    program_conds.join(", ")
                ));
            } else {
                let cond = &program_conds[0];
                let decision = decisions.resolve(&dec::Request {
                    key: format!("am_conditional:{cond}"),
                    kind: "am_conditional".to_string(),
                    where_: format!("{makefile_name} ({})", program.name),
                    summary: format!("{} is built only `if {cond}`", program.name),
                    context: am_block(am_text, &makefile_name, cond),
                })?;
                match decision {
                    Some(decision) if !decision.never() => {
                        if decision.arm.is_some() {
                            gate = decision.arm;
                        }
                    }
                    _ => {
                        notes.push(format!(
                            "{makefile_name}: {} left out (`if {cond}` undecided or never)",
                            program.name
                        ));
                        continue;
                    }
                }
            }
        }
        let (extra, mut arms, probe, probe_arms) = conditional_sources(
            &program.sources,
            state,
            decisions,
            &makefile_name,
            &program.name,
            am_text,
            prefix,
            notes,
        )?;
        included.extend(extra);
        let mut srcs: Vec<String> = included
            .iter()
            .filter(|s| has_suffix(&s.path, &SOURCE_SUFFIXES))
            .map(|s| source_label(prefix, &s.path))
            .collect();
        srcs.sort();
        let (probe_label, probe_arm_labels) =
            probe_conditioned_srcs(package, &format!("{prefix}{}", program.name), &probe, Some(&probe_arms));
        if let Some(label) = truthy(probe_label.as_deref()) {
            srcs.push(label.to_string());
        }
        for (arm_label, arm_target) in &probe_arm_labels {
            arms.entry(arm_label.clone()).or_default().push(arm_target.clone());
        }
        let (generated, gen_includes) = generated_sources(
            package,
            mk,
            canonical,
            &included,
            prefix,
            Some(src),
            Some(&mut *state),
            Some(&mut *notes),
        );
        srcs.extend(generated);
        let with_built: Vec<Source> = included.iter().cloned().chain(built_sources(mk, &included)).collect();
        let (written, excluded) = generated_files(
            package,
            mk,
            prefix,
            &with_built,
            src,
            notes,
            decisions,
            &program.name,
            Some(&mut *state),
        )?;
        let provided = providing_deps(&excluded, state);
        record_generated_headers(&written, state);
        srcs = {
            let mut kept: Vec<String> = srcs.iter().filter(|p| !excluded.contains(p)).cloned().collect();
            kept.extend(written.iter().filter(|g| !srcs.contains(g)).cloned());
            kept
        };
        {
            let mut with_arms: Vec<String> = srcs.clone();
            with_arms.extend(arms.values().flatten().cloned());
            let extra_headers: BTreeSet<String> = directory_generated_headers(&with_arms, state)
                .into_iter()
                .filter(|h| !srcs.contains(h))
                .collect();
            srcs.extend(extra_headers);
        }
        if arms.len() == 1 && !build_attrs.contains_key("target_compatible_with") {
            let (only_label, gated) = arms.first().expect("one arm");
            let gate_matches = gate.as_deref() == Some(only_label.as_str());
            let no_sources = !srcs.iter().any(|s| has_suffix(s, &SOURCE_SUFFIXES));
            // `gate in (None, arm) and no sources or gate == arm`, as the Python spells it.
            if gate_matches || (gate.is_none() && no_sources) {
                // grub-mount: every source sits under `if COND_GRUB_MOUNT`, decided as a config
                // setting.  A select() with an empty default arm would be a binary with no sources
                // when the option is off; the program exists only when it is on.
                let mut all: IndexSet<String> = srcs.iter().cloned().collect();
                all.extend(gated.iter().cloned());
                gate = Some(only_label.clone());
                srcs = sort_by_label(all.into_iter().collect());
                arms = IndexMap::new();
            }
        }
        if let Some(gate) = &gate
            && !build_attrs.contains_key("target_compatible_with")
        {
            build_attrs.insert(
                "target_compatible_with".to_string(),
                AttrValue::Raw(compatible_with([gate], true)),
            );
            comments.push(format!(
                "Built when {gate} is set: the program is under that conditional."
            ));
        }
        if srcs.is_empty() {
            // gawk's grcat: its only source is generated by a recipe left out by decision.
            notes.push(format!(
                "{makefile_name}: {} has no source left to compile; no target emitted",
                program.name
            ));
            continue;
        }
        let included_paths: Vec<String> = included.iter().map(|s| s.path.clone()).collect();
        let textual = textual_includes(src, prefix.trim_end_matches('/'), &included_paths);
        if !textual.is_empty() && headers_lib.is_some() {
            let headers_name = headers_lib.as_deref().expect("a headers library");
            let rule = rules_mut(&mut package.after)
                .find(|r| r.name == headers_name)
                .expect("the headers library was appended above");
            let mut merged: BTreeSet<String> = strings(rule.attrs.get("textual_hdrs"))
                .expect("textual_hdrs is a list")
                .into_iter()
                .collect();
            merged.extend(textual.iter().cloned());
            rule.attrs
                .insert("textual_hdrs".to_string(), AttrValue::strings(merged));
        } else if !textual.is_empty() {
            root_textual(package, &textual, notes);
        }
        let mut srcs_value_attr = srcs_value(&sort_by_label(srcs.clone()), &arms, Some(&mut *package));
        let mut dep_arms: Arms = IndexMap::new();
        let (mut deps, mut linkopts) = link_items(
            link_items_of.get(canonical).map(Vec::as_slice).unwrap_or(&[]),
            libraries,
            notes,
            &makefile_name,
            &program.name,
            decisions,
            Some(&mut *state),
            Some(&mut dep_arms),
            false,
        )?;
        extend_missing(&mut deps, provided);
        // automake's -I. lets tests/api/test-api.c include "tests/win-shim.h": the whole
        // top-level directory of each source comes along (below, once the flags are known).
        let source_dirs: Vec<String> = if headers_lib.is_none() {
            srcs.iter()
                .filter(|p| p.contains('/'))
                .map(|p| p.split('/').next().unwrap_or(p).to_string())
                .collect::<BTreeSet<String>>()
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        // `src_cksum_LDADD += $(cksum_pclmul_ldadd)` under `if USE_PCLMUL_CRC32`: the words
        // join the deps as the am_conditional decision says (ALWAYS, or in a select() arm).
        // ppp's `pppd_LIBS += $(CRYPT_LIBS)` under `if LINUX` with `pppd_LDADD = $(pppd_LIBS)`:
        // the conditional words of a helper variable LDADD expands count like LDADD's own.
        let mut entries: Vec<(String, String)> = mk
            .conditional_variables
            .get(&format!("{canonical}_LDADD"))
            .cloned()
            .unwrap_or_default();
        let raw_words: &Vec<String> = if program.ldadd.is_empty() {
            &default_ldadd
        } else {
            &program.ldadd
        };
        for raw in raw_words {
            if let Some(helper) = make_var_name(raw)
                && mk.conditional_variables.contains_key(&helper)
                && !helper.ends_with("_LDADD")
            {
                entries.extend(mk.conditional_variables[&helper].iter().cloned());
            }
        }
        let mut linkopt_arms: Arms = IndexMap::new();
        for (word, cond) in &entries {
            let (verdict, label) = resolve_conditional(cond, state, decisions)?;
            match &verdict {
                Verdict::Never => continue,
                Verdict::Unsettled(why) if label.is_none() => {
                    notes.push(format!(
                        "{makefile_name}: {} links {word} under `if {cond}`; left out ({why})",
                        program.name
                    ));
                    continue;
                }
                _ => {}
            }
            let mut scoped: IndexMap<String, Vec<String>> = mk.variables.clone();
            for (var, var_entries) in &mk.conditional_variables {
                scoped.entry(var.clone()).or_insert_with(|| {
                    var_entries
                        .iter()
                        .filter(|(_, c)| c == cond)
                        .map(|(w, _)| w.clone())
                        .collect()
                });
            }
            let words = gnulibmk::expand_variables(std::slice::from_ref(word), &scoped, 0);
            let arm_vars: Vec<String> = link_vars(&words, state)
                .into_iter()
                .filter(|v| !link_vars_all.contains(v))
                .collect();
            if !arm_vars.is_empty() {
                // `$(CRYPT_LIBS)`: a subst the autoconf target decides; the shared linkopts
                // target carries it, and its own condition (the probe) gates the option.
                link_vars_all.extend(arm_vars.iter().cloned());
                ensure_linkopts(package, &arm_vars);
            }
            // With `state`, a pkg-config `$(X_LIBS)` among the words is the registry library it
            // stands for; `under_condition` keeps LIBS out of the arm, where they would duplicate
            // the unconditional deps (Bazel rejects a label listed twice in `deps`).
            let (arm_deps, arm_linkopts) = link_items(
                &words,
                libraries,
                notes,
                &makefile_name,
                &program.name,
                decisions,
                Some(&mut *state),
                None,
                true,
            )?;
            if verdict == Verdict::Holds {
                extend_missing(&mut deps, arm_deps);
                extend_missing(&mut linkopts, arm_linkopts);
            } else if let Some(label) = label {
                // the one other case left by the `continue` above
                let arm = dep_arms.entry(label.clone()).or_default();
                for d in arm_deps {
                    if !deps.contains(&d) && !arm.contains(&d) {
                        arm.push(d);
                    }
                }
                let arm = linkopt_arms.entry(label).or_default();
                for o in arm_linkopts {
                    if !arm.contains(&o) {
                        arm.push(o);
                    }
                }
            }
        }
        if let Some(headers_name) = &headers_lib {
            if !deps.contains(&format!(":{headers_name}")) {
                deps.insert(0, format!(":{headers_name}"));
            }
        } else {
            extend_missing(&mut deps, config_deps(state));
        }
        let companions: Vec<String> = state
            .private_header_libs
            .iter()
            .filter(|(lib, p)| deps.contains(*lib) && !deps.contains(*p))
            .map(|(_, p)| p.clone())
            .collect();
        deps.extend(companions);
        // A library linked only under an option (`if WITH_X` / `prog_LDADD += libbar.a`) sits in
        // that option's select() arm; its `_private_headers` companion goes into the same arm,
        // not the unconditional deps, so its headers are visible exactly when it is linked.
        for arm in dep_arms.values_mut() {
            let companions: Vec<String> = state
                .private_header_libs
                .iter()
                .filter(|(lib, p)| arm.contains(*lib) && !deps.contains(*p) && !arm.contains(*p))
                .map(|(_, p)| p.clone())
                .collect();
            arm.extend(companions);
        }
        if !link_vars_all.is_empty() {
            deps.push(":linkopts".to_string());
        }
        let (defines, flag_copts, standards, mut flag_includes, copt_arms, define_arms, include_arms) =
            preprocessor_flags(mk, canonical, prefix.trim_end_matches('/'), notes, state, decisions)?;
        deps = gnulib_deps(
            state,
            &deps,
            prefix.trim_end_matches('/'),
            &flag_includes,
            libraries.is_empty(),
            None,
        );
        // The same for a gnulib archive linked only under an option: its private headers
        // library joins the arm (after gnulib_deps, which handles the unconditional case).
        for arm in dep_arms.values_mut() {
            for lib in &state.gnulib_libraries {
                if arm.contains(&lib.label)
                    && !deps.contains(&lib.private_headers_label)
                    && !arm.contains(&lib.private_headers_label)
                {
                    arm.push(lib.private_headers_label.clone());
                }
            }
        }
        if !source_dirs.is_empty() && state.package_path == "." && flag_includes.iter().any(|d| d == ".") {
            // Root package with -I$(top_srcdir): the headers are included by their repository
            // paths (`<tests/win-shim.h>`), which `includes = ["."]` cannot say there (rules_cc
            // rejects the repository root): a headers library with `strip_include_prefix = "/"`
            // serves them, shared by the programs of the directory.
            let headers_name = format!("{}_headers", source_dirs.join("_"));
            if !rules(&package.after).any(|r| r.name == headers_name) {
                let mut rule = Rule::new("cc_library", headers_name.clone());
                rule.attrs.insert(
                    "hdrs".to_string(),
                    AttrValue::Raw(headers_glob(
                        header_patterns(src, &source_dirs, ".h"),
                        Vec::<String>::new(),
                        "    ",
                    )),
                );
                rule.attrs
                    .insert("strip_include_prefix".to_string(), AttrValue::from("/"));
                rule.comments.push(format!(
                    "{makefile_name}: the headers under {}/, which -I$(top_srcdir) let the programs include by path.",
                    source_dirs.join(", ")
                ));
                rule.load_from = Some("@rules_cc//cc:cc_library.bzl".to_string());
                package.after.push(Statement::Rule(rule));
            }
            deps.push(format!(":{headers_name}"));
            flag_includes.retain(|d| d != ".");
        } else if !source_dirs.is_empty() {
            srcs_value_attr = AttrValue::Raw(with_headers(package, src, srcs_value_attr, &source_dirs));
        }
        let mut no_exports: Exports = IndexMap::new();
        let (include_deps, flag_includes) = include_dir_deps(
            package,
            &flag_includes,
            src,
            &mut no_exports,
            notes,
            prefix.trim_end_matches('/'),
        );
        extend_missing(&mut deps, include_deps);
        let deps_attr = deps_value(&sort_by_label(deps.clone()), &dep_arms);
        let mut attrs: IndexMap<String, AttrValue> = IndexMap::new();
        attrs.insert("srcs".to_string(), srcs_value_attr);
        attrs.insert(
            "copts".to_string(),
            AttrValue::Raw(copts_value(&flag_copts, &copt_arms)),
        );
        let mut all_defines = vec!["HAVE_CONFIG_H".to_string()];
        all_defines.extend(defines.iter().cloned());
        attrs.insert("local_defines".to_string(), defines_value(&all_defines, &define_arms));
        attrs.insert("deps".to_string(), deps_attr);
        attrs.extend(public(program.installed));
        attrs.extend(template_var_toolchains(&defines, &define_arms, state));
        if !flag_includes.is_empty() || !gen_includes.is_empty() || !include_arms.is_empty() {
            let merged: BTreeSet<String> = flag_includes.iter().chain(gen_includes.iter()).cloned().collect();
            let merged: Vec<String> = merged.into_iter().collect();
            attrs.insert("includes".to_string(), includes_value(&merged, &include_arms));
        }
        record_makefile_standards(&standards, state);
        if !linkopts.is_empty() || !linkopt_arms.is_empty() {
            attrs.insert("linkopts".to_string(), linkopts_value(&linkopts, &linkopt_arms));
        }
        let build_comment = build_attrs.shift_remove("_comment");
        if let Some(AttrValue::Str(comment)) = build_comment {
            comments.push(comment);
        }
        attrs.extend(build_attrs);
        let mut rule = Rule::new("cc_binary", format!("{prefix}{}", program.name));
        rule.attrs = attrs;
        rule.comments = comments;
        rule.load_from = Some("@rules_cc//cc:cc_binary.bzl".to_string());
        package.after.push(Statement::Rule(rule));
        // `@patch//:patch` for `src/patch`: the registry's modules name the
        // program after the module at the root; an alias keeps that address
        // when nothing else has taken the name.
        rule_names.extend(package.after[scanned..].iter().filter_map(|item| match item {
            Statement::Rule(rule) => Some(rule.name.clone()),
            _ => None,
        }));
        scanned = package.after.len();
        // a non-recursive Makefile.am names it `sed/sed`
        let bare = program.name.rsplit('/').next().unwrap_or(&program.name).to_string();
        if format!("{prefix}{}", program.name) != bare && !rule_names.contains(&bare) {
            let mut rule = Rule::new("alias", bare.clone());
            rule.attrs.insert(
                "actual".to_string(),
                AttrValue::from(format!(":{prefix}{}", program.name)),
            );
            rule.attrs.extend(public(program.installed));
            rule.comments.push(format!(
                "{bare} at the root, as the registry addresses a module's program."
            ));
            package.after.push(Statement::Rule(rule));
        }
    }
    let mut conditionals: Vec<&String> = mk.conditionals.iter().collect();
    conditionals.sort();
    for name in conditionals {
        if !state.am_conditionals.contains_key(name) {
            notes.push(format!(
                "{makefile_name}: `if {name}` has no AM_CONDITIONAL the converter followed"
            ));
        }
    }
    Ok(())
}

/// The attributes that say when an `EXTRA_PROGRAMS` candidate builds, or None when it does not.
///
/// configure's value of the substituted `*_PROGRAMS` variable (`state.program_lists`) names the
/// program under a condition: unconditionally (a plain target), under a host-OS condition
/// (`target_compatible_with`), or under a probe result, which a target's existence cannot depend
/// on: `tags = ["manual"]` so `//...` leaves it alone, the condition in a comment and in the
/// report.  A `program:` decision overrides, for any program: ALWAYS, NEVER, MANUAL or the
/// platforms it builds on (readline's examples/rlptytest, Linux only).  The comment travels as
/// the `_comment` entry, which `programs` pops.
pub(crate) fn substituted_program_attrs(
    program: &Program,
    mk: &Makefile,
    state: &mut ProjectState,
    decisions: &mut dec::Decisions,
    notes: &mut Vec<String>,
    makefile_name: &str,
    prefix: &str,
) -> Result<Option<IndexMap<String, AttrValue>>, DecisionError> {
    let target = format!("{prefix}{}", program.name);
    let bare = program.name.rsplit('/').next().unwrap_or(&program.name).to_string();
    let listed: Vec<(Cond, String)> = state
        .program_lists
        .iter()
        .filter(|(var, _)| mk.substituted_targets.contains_key(*var))
        .flat_map(|(_, entries)| entries.iter())
        .filter(|entry| entry.name == bare)
        .map(|entry| (entry.cond.clone(), entry.source.clone()))
        .collect();
    let key = format!("program:{target}"); // the program's path from the project root, the key the report names
    let mut decision = decisions.optional(&key, "program")?;
    for older in [format!("program:{}", program.name), format!("program:{bare}")] {
        // decisions files written to earlier spellings
        if decision.is_none() && older != key {
            decision = decisions.optional(&older, "program")?;
        }
    }
    if let Some(decision) = decision {
        if decision.never() {
            notes.push(format!("{makefile_name}: {}: not built ({key} is NEVER)", program.name));
            return Ok(None);
        }
        if decision.always() {
            return Ok(Some(IndexMap::new()));
        }
        if decision.manual() {
            state.manual_programs.push((target, format!("{key} is MANUAL")));
            return Ok(Some(IndexMap::from([
                ("tags".to_string(), AttrValue::from(vec!["manual"])),
                (
                    "_comment".to_string(),
                    AttrValue::from(format!("{key} is MANUAL: defined, left out of `//...`")),
                ),
            ])));
        }
        return Ok(Some(IndexMap::from([(
            "target_compatible_with".to_string(),
            AttrValue::Raw(compatible_with(decision.platforms.unwrap_or_default(), true)),
        )])));
    }
    if !program.substituted {
        return Ok(Some(IndexMap::new()));
    }
    if listed.is_empty() {
        notes.push(format!(
            "{makefile_name}: {} is not among the programs configure builds (an EXTRA_PROGRAMS candidate it never \
             adds, or a rule `all` does not reach); no target (decide {key} to build it)",
            program.name
        ));
        return Ok(None);
    }
    let cond = df::disj(listed.iter().map(|(cond, _)| cond.clone()));
    if cond == Cond::TRUE {
        return Ok(Some(IndexMap::new()));
    }
    if let Some(excluded) = platform_exceptions(Some(&cond)) {
        return Ok(Some(IndexMap::from([(
            "target_compatible_with".to_string(),
            AttrValue::Raw(compatible_with(excluded, false)),
        )])));
    }
    let why = truthy(lower::expression(&cond).expr.as_deref())
        .map(str::to_string)
        .unwrap_or_else(|| describe_in(state, &cond));
    state.manual_programs.push((target, why.clone()));
    Ok(Some(IndexMap::from([
        ("tags".to_string(), AttrValue::from(vec!["manual"])),
        (
            "_comment".to_string(),
            AttrValue::from(format!(
                "configure builds {} only when {why} ({}); a target cannot depend on a probe result, so `manual` \
                 keeps it out of `//...` (decide {key} with the platforms it builds on)",
                program.name, listed[0].1
            )),
        ),
    ])))
}

// -- small helpers --------------------------------------------------------------------------

/// The rules among a package's statements.
fn rules(statements: &[Statement]) -> impl Iterator<Item = &Rule> {
    statements.iter().filter_map(|statement| match statement {
        Statement::Rule(rule) => Some(rule),
        _ => None,
    })
}

/// The rules among a package's statements, mutably.
fn rules_mut(statements: &mut [Statement]) -> impl Iterator<Item = &mut Rule> {
    statements.iter_mut().filter_map(|statement| match statement {
        Statement::Rule(rule) => Some(rule),
        _ => None,
    })
}

/// Python's truthiness of an optional string: `None` and the empty string are falsy.
fn truthy(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

/// Whether `path` ends with one of `suffixes` (`str.endswith` with a tuple).
fn has_suffix(path: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|suffix| path.ends_with(suffix))
}

/// `out += [x for x in items if x not in out]`: the filter sees `out` before the extension.
/// The libraries `generated:` decisions take the left-out files of `excluded` from
/// (`state.generated_deps`): deps of the rule that would have compiled them.
fn providing_deps(excluded: &[String], state: &ProjectState) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for path in excluded {
        for label in state.generated_deps.get(path).into_iter().flatten() {
            if !out.contains(label) {
                out.push(label.clone());
            }
        }
    }
    out
}

fn extend_missing(out: &mut Vec<String>, items: Vec<String>) {
    let added: Vec<String> = items.into_iter().filter(|item| !out.contains(item)).collect();
    out.extend(added);
}

/// `sorted(labels, key=label_sort_key)`.
fn sort_by_label(mut labels: Vec<String>) -> Vec<String> {
    labels.sort_by_key(|label| label_sort_key(label));
    labels
}

/// `os.path.join(a, b)` for posix paths.
fn os_path_join(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `os.path.dirname(path)` for posix paths.
fn os_path_dirname(path: &str) -> String {
    match path.rfind('/') {
        None => String::new(),
        Some(i) => {
            let head = &path[..i + 1];
            if head.chars().all(|c| c == '/') {
                head.to_string()
            } else {
                head.trim_end_matches('/').to_string()
            }
        }
    }
}

/// `os.path.basename(path)` for posix paths.
fn os_path_basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// `os.path.dirname(h) or "."`.
fn dirname_or_dot(path: &str) -> String {
    let directory = os_path_dirname(path);
    if directory.is_empty() {
        ".".to_string()
    } else {
        directory
    }
}

/// `Path(text).name`: the last component of a path, trailing slashes dropped.
fn path_name(text: &str) -> String {
    let trimmed = text.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

/// `os.path.normpath(path)` for posix paths.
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

/// `Path(src).glob("*<suffix>")`: the names of the entries of `src` with the suffix.
fn glob_names(src: &Path, suffix: &str) -> IndexSet<String> {
    let mut out: IndexSet<String> = IndexSet::new();
    if let Ok(entries) = std::fs::read_dir(src) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(suffix) {
                out.insert(name);
            }
        }
    }
    out
}

/// `Path(root).rglob("*<suffix>")`: the entries under `root` (files or directories, symlinked
/// directories not entered) whose name ends with the suffix, as posix paths relative to `root`.
fn rglob(root: &Path, suffix: &str) -> Vec<String> {
    fn walk(dir: &Path, relative: &str, suffix: &str, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            if name.ends_with(suffix) {
                out.push(path.clone());
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&entry.path(), &path, suffix, out);
            }
        }
    }
    let mut out: Vec<String> = Vec::new();
    walk(root, "", suffix, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh `ProjectState` (its inherent `default(name)` shadows the trait's).
    fn fresh() -> ProjectState {
        <ProjectState as Default>::default()
    }

    fn state_with_libs() -> ProjectState {
        let mut state = fresh();
        state
            .configure_libs
            .insert("lzma".to_string(), "@xz//:lzma".to_string());
        state
            .subst_values
            .insert("LIBLZMA".to_string(), vec!["".to_string(), "-llzma".to_string()]);
        state
            .subst_values
            .insert("LIBFOO".to_string(), vec!["-lfoo -llzma".to_string()]);
        state
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// The `automake._link_vars` assertions of gnulibmk_test.py's `test_makefile_am`.
    #[test]
    fn test_makefile_am() {
        let ldadd = strs(&["libver.a", "lib/libgzip.a", "$(CLOCK_TIME_LIB)", "$(FDATASYNC_LIB)"]);
        assert_eq!(link_vars(&ldadd, &fresh()), strs(&["CLOCK_TIME_LIB", "FDATASYNC_LIB"]));
        // A variable configure sets to `-l` words of registry libraries only (`LIBLZMA` = `-llzma`,
        // the module xz) names deps every target has already: not a linkopts variable.  One with a
        // word the registry does not cover stays.
        let mut state = state_with_libs();
        assert_eq!(
            link_vars(&strs(&["$(LIBLZMA)", "$(LIBFOO)"]), &state),
            strs(&["LIBFOO"])
        );
        // What configure appended to LIBS for a system library is on every link line.
        state.configure_link_vars = strs(&["ac_cv_search_dlopen_LIBS"]);
        assert_eq!(
            link_vars(&strs(&["$(LIBFOO)"]), &state),
            strs(&["ac_cv_search_dlopen_LIBS", "LIBFOO"])
        );
        assert_eq!(link_vars(&[], &state), strs(&["ac_cv_search_dlopen_LIBS"]));
    }

    /// The `_split_deps` assertions of translate_test.py's `test_link_order_and_root_includes`.
    #[test]
    fn test_split_deps() {
        let exports: Exports =
            IndexMap::from([(":config_headers".to_string(), IndexSet::from(["config.h".to_string()]))]);
        let includes = |names: &[&str]| -> IndexSet<String> { names.iter().map(|s| s.to_string()).collect() };
        assert_eq!(
            split_deps(
                &strs(&[":config_headers", "@xz//:lzma"]),
                &exports,
                &includes(&["stdio.h"])
            ),
            (vec![], strs(&[":config_headers", "@xz//:lzma"]))
        );
        assert_eq!(
            split_deps(
                &strs(&[":config_headers", "@xz//:lzma"]),
                &exports,
                &includes(&["lzma.h"])
            ),
            (strs(&["@xz//:lzma"]), strs(&[":config_headers"]))
        );
        // The table's headers, where the label would not suggest them: a public header including
        // curses.h keeps ncurses a dep; without it, the library is an implementation detail.
        assert_eq!(
            split_deps(&strs(&["@ncurses//:ncurses"]), &exports, &includes(&["curses.h"])),
            (strs(&["@ncurses//:ncurses"]), vec![])
        );
        assert_eq!(
            split_deps(&strs(&["@ncurses//:ncurses"]), &exports, &includes(&["stdio.h"])),
            (vec![], strs(&["@ncurses//:ncurses"]))
        );
    }

    /// The `_template_var_toolchains` assertions of translate_test.py's `test_value_options`.
    #[test]
    fn test_template_var_toolchains() {
        let state = fresh();
        let defines = strs(&["PPPD_RUNTIME_DIR=\"\\\"$(PPPD_RUNTIME_DIR)\\\"\""]);
        assert_eq!(
            template_var_toolchains(&defines, &IndexMap::new(), &state),
            IndexMap::from([("toolchains".to_string(), AttrValue::from(vec![":autoconf"]))])
        );
        assert_eq!(
            template_var_toolchains(&strs(&["HAVE_CONFIG_H"]), &IndexMap::new(), &state),
            IndexMap::new()
        );
        let mut sub = fresh();
        sub.package_path = "extension".to_string();
        let arms: Arms = IndexMap::from([(":x_enabled".to_string(), strs(&["Y=\"$(Y)\""]))]);
        assert_eq!(
            template_var_toolchains(&[], &arms, &sub),
            IndexMap::from([("toolchains".to_string(), AttrValue::from(vec!["//:autoconf"]))])
        );
    }

    #[test]
    fn registry_covered_needs_registry_words_only() {
        let state = state_with_libs();
        assert!(registry_covered("LIBLZMA", &state));
        assert!(!registry_covered("LIBFOO", &state));
        assert!(!registry_covered("LIBNONE", &state));
    }

    #[test]
    fn public_visibility() {
        assert_eq!(
            public(true),
            IndexMap::from([("visibility".to_string(), AttrValue::from(vec!["//visibility:public"]))])
        );
        assert!(public(false).is_empty());
    }

    #[test]
    fn ensure_linkopts_creates_then_merges() {
        let mut package = Package::new("", "");
        ensure_linkopts(&mut package, &strs(&["B", "A"]));
        ensure_linkopts(&mut package, &strs(&["C", "A"]));
        let rule = rules(&package.after).next().unwrap();
        assert_eq!(rule.kind, "autoconf_linkopts");
        assert_eq!(rule.name, "linkopts");
        assert_eq!(rule.attrs["vars"], AttrValue::from(vec!["A", "B", "C"]));
        assert_eq!(rule.attrs["deps"], AttrValue::from(vec![":autoconf"]));
        assert_eq!(rule.load_from.as_deref(), Some("//autoconf:autoconf_linkopts.bzl"));
        assert_eq!(package.after.len(), 1);
    }

    #[test]
    fn object_re_and_directory_library() {
        let m = OBJECT_RE.captures("mpz/abs$U.lo").unwrap();
        assert_eq!((&m["dir"], &m["name"]), ("mpz", "abs"));
        let m = OBJECT_RE.captures("rand/randmt.o").unwrap();
        assert_eq!((&m["dir"], &m["name"]), ("rand", "randmt"));
        assert!(OBJECT_RE.captures("mpq/add$(U).lo").is_some());
        assert!(OBJECT_RE.captures("add.lo").is_none());
        assert!(OBJECT_RE.captures("$(top_builddir)/mpz/add.lo").is_none());
        let libraries: Libraries = IndexMap::from([
            ("libgmp.la".to_string(), ":gmp".to_string()),
            ("mpz/libmpz.la".to_string(), ":mpz/mpz".to_string()),
            ("mpq/liba.la".to_string(), ":mpq/a".to_string()),
            ("mpq/libb.la".to_string(), ":mpq/b".to_string()),
        ]);
        assert_eq!(directory_library("mpz", &libraries).as_deref(), Some(":mpz/mpz"));
        assert_eq!(directory_library("mpq", &libraries), None);
        assert_eq!(directory_library("rand", &libraries), None);
    }

    #[test]
    fn header_path_resolves_automake_roots() {
        assert_eq!(
            header_path("$(top_srcdir)/include/x.h", "lib").as_deref(),
            Some("include/x.h")
        );
        assert_eq!(header_path("$(srcdir)/x.h", "lib").as_deref(), Some("lib/x.h"));
        assert_eq!(header_path("../include/x.h", "lib").as_deref(), Some("include/x.h"));
        assert_eq!(header_path("x.h", "").as_deref(), Some("x.h"));
        assert_eq!(header_path("../x.h", ""), None);
        assert_eq!(header_path("$(FOO)/x.h", "lib"), None);
        assert_eq!(header_path("./a/../b.h", "src").as_deref(), Some("src/b.h"));
    }

    #[test]
    fn normpath_follows_python() {
        assert_eq!(normpath(""), ".");
        assert_eq!(normpath("a/./b/../c"), "a/c");
        assert_eq!(normpath("../a"), "../a");
        assert_eq!(normpath("a/../.."), "..");
        assert_eq!(normpath("/a/../.."), "/");
        assert_eq!(normpath("//a"), "//a");
        assert_eq!(normpath("///a//b/"), "/a/b");
        assert_eq!(os_path_join("", "x"), "x");
        assert_eq!(os_path_join("a/", "x"), "a/x");
        assert_eq!(os_path_join("a", "/x"), "/x");
        assert_eq!(os_path_dirname("a/b/c.h"), "a/b");
        assert_eq!(os_path_dirname("c.h"), "");
        assert_eq!(os_path_dirname("/c.h"), "/");
        assert_eq!(path_name("lib/config.h:lib/config.hin"), "config.hin");
    }

    #[test]
    fn deps_and_linkopts_values_without_arms_are_lists() {
        assert_eq!(
            deps_value(&strs(&[":a", "@b//:b"]), &IndexMap::new()),
            AttrValue::from(vec![":a", "@b//:b"])
        );
        assert_eq!(
            linkopts_value(&strs(&["-lm"]), &IndexMap::new()),
            AttrValue::from(vec!["-lm"])
        );
    }

    #[test]
    fn single_arm_label_rejects_complements() {
        assert_eq!(
            single_arm_label(Some(":x_enabled".to_string())).as_deref(),
            Some(":x_enabled")
        );
        assert_eq!(single_arm_label(Some("!:x_enabled".to_string())), None);
        assert_eq!(single_arm_label(None), None);
    }

    #[test]
    fn option_arm_of_one_option() {
        let mut state = fresh();
        assert_eq!(option_arm(None, &mut state), None);
        assert_eq!(option_arm(Some(&Cond::TRUE), &mut state), None);
        let cond = Cond::flag_value("pcre", "yes");
        assert_eq!(option_arm(Some(&cond), &mut state).as_deref(), Some(":pcre_enabled"));
        let unexpressed = Cond::truthy("ac_cv_func_x");
        assert_eq!(option_arm(Some(&unexpressed), &mut state), None);
    }

    #[test]
    fn link_items_resolves_tree_registry_and_decisions() {
        let libraries: Libraries = IndexMap::from([("libver.a".to_string(), ":ver".to_string())]);
        let mut notes: Vec<String> = Vec::new();
        let mut decisions = dec::Decisions::new(IndexMap::new());
        let mut state = fresh();
        state.tarname = "gzip".to_string();
        let items = strs(&[
            "libver.a",
            "-lz",
            "-lfoo",
            "-L/opt/lib",
            "$(CLOCK_TIME_LIB)",
            "lib/mystery.o",
        ]);
        let (deps, linkopts) = link_items(
            &items,
            &libraries,
            &mut notes,
            "src/Makefile.am",
            "gzip",
            &mut decisions,
            Some(&mut state),
            None,
            false,
        )
        .unwrap();
        assert_eq!(deps, strs(&[":ver", "@zlib//:z"]));
        assert_eq!(linkopts, strs(&["-lfoo", "-L/opt/lib"]));
        assert_eq!(
            notes,
            strs(&[
                "src/Makefile.am: gzip links -lz: the registry module zlib (@zlib//:z)",
                "src/Makefile.am: gzip links lib/mystery.o; left out (link decision missing or IGNORE)",
            ])
        );
        assert_eq!(state.external_modules.keys().collect::<Vec<_>>(), vec!["zlib"]);
        assert_eq!(decisions.unused(), Vec::<String>::new());
        // The project's own library (`-lgzip` with tarname gzip) is not the registry's module.
        let mut state = fresh();
        state.tarname = "zlib".to_string();
        let (deps, linkopts) = link_items(
            &strs(&["-lz"]),
            &libraries,
            &mut Vec::new(),
            "Makefile.am",
            "example",
            &mut decisions,
            Some(&mut state),
            None,
            false,
        )
        .unwrap();
        assert_eq!((deps, linkopts), (vec![], strs(&["-lz"])));
    }

    #[test]
    fn link_items_seeds_configure_libs_into_arms() {
        let mut state = fresh();
        state
            .configure_libs
            .insert("mpfr".to_string(), "@mpfr//:mpfr".to_string());
        state.configure_libs.insert("m".to_string(), "@m//:m".to_string());
        state
            .library_arms
            .insert("@mpfr//:mpfr".to_string(), ":mpfr_enabled".to_string());
        let mut notes: Vec<String> = Vec::new();
        let mut decisions = dec::Decisions::new(IndexMap::new());
        let mut dep_arms: Arms = IndexMap::new();
        let (deps, _) = link_items(
            &[],
            &IndexMap::new(),
            &mut notes,
            "Makefile.am",
            "gawk",
            &mut decisions,
            Some(&mut state),
            Some(&mut dep_arms),
            false,
        )
        .unwrap();
        assert_eq!(deps, strs(&["@m//:m"]));
        assert_eq!(
            dep_arms,
            IndexMap::from([(":mpfr_enabled".to_string(), strs(&["@mpfr//:mpfr"]))])
        );
        assert!(notes.is_empty());
        // Without arms to put it in, the library is linked unconditionally and noted.
        let (deps, _) = link_items(
            &[],
            &IndexMap::new(),
            &mut notes,
            "Makefile.am",
            "gawk",
            &mut decisions,
            Some(&mut state),
            None,
            false,
        )
        .unwrap();
        assert_eq!(deps, strs(&["@m//:m", "@mpfr//:mpfr"]));
        assert_eq!(
            notes,
            strs(&[
                "Makefile.am: gawk links @mpfr//:mpfr, found under :mpfr_enabled, unconditionally (no select() here)"
            ])
        );
        // Under a conditional nothing is seeded.
        let (deps, _) = link_items(
            &[],
            &IndexMap::new(),
            &mut Vec::new(),
            "Makefile.am",
            "gawk",
            &mut decisions,
            Some(&mut state),
            None,
            true,
        )
        .unwrap();
        assert!(deps.is_empty());
    }

    #[test]
    fn convenience_aliases_for_subdirectory_targets() {
        let mut package = Package::new("", "");
        let mut grep = Rule::new("cc_binary", "src/grep");
        grep.attrs
            .insert("visibility".to_string(), AttrValue::from(vec!["//visibility:public"]));
        package.after.push(Statement::Rule(grep));
        package
            .after
            .push(Statement::Rule(Rule::new("cc_library", "lib/gpiod")));
        package
            .after
            .push(Statement::Rule(Rule::new("cc_library", "lib/gpiod_private_headers")));
        package
            .after
            .push(Statement::Rule(Rule::new("cc_library", "src/headers")));
        package.after.push(Statement::Rule(Rule::new("cc_library", "a/x")));
        package.after.push(Statement::Rule(Rule::new("cc_library", "b/x")));
        convenience_aliases(&mut package);
        let aliases: Vec<&Rule> = rules(&package.after).filter(|r| r.kind == "alias").collect();
        assert_eq!(aliases.len(), 2);
        assert_eq!(aliases[0].name, "grep");
        assert_eq!(aliases[0].attrs["actual"], AttrValue::from(":src/grep"));
        assert_eq!(
            aliases[0].attrs["visibility"],
            AttrValue::from(vec!["//visibility:public"])
        );
        assert_eq!(aliases[0].comments, strs(&["Convenience alias for src/grep."]));
        assert_eq!(aliases[1].name, "gpiod");
        assert!(!aliases[1].attrs.contains_key("visibility"));
    }

    #[test]
    fn test_defined_functions_and_their_calls() {
        let sh = "char *\nfnx_fromfs (char *fname, size_t fnlen)\n{\n  return fname;\n}\n\
                  static int helper(int x) {\n  if (x)\n    return other (x);\n  return 0;\n}\n\
                  extern int declared (int);\n";
        let functions = defined_functions(sh);
        assert!(functions.contains("fnx_fromfs") && !functions.contains("helper"));
        assert!(!defined_functions("static void\ncleanup (void)\n{\n}\n").contains("cleanup"));
        assert!(!functions.contains("declared") && !functions.contains("other") && !functions.contains("if"));
        assert!(calls_any("  name = fnx_fromfs (name, len);\n", &functions));
        assert!(!calls_any("  name = fnx_tofs (name, len);\n", &functions));
    }

    #[test]
    fn link_order_edges_follow_ldadd_order_without_cycles() {
        let mut mk = gnulibmk::parse(
            "bin_PROGRAMS = grub\ngrub_LDADD = libmods.a libkern.a libgcry.a\nnoinst_LIBRARIES = libmods.a \
             libkern.a libgcry.a\nlibmods_a_SOURCES = m.c\nlibkern_a_SOURCES = k.c\nlibgcry_a_SOURCES = g.c\n",
        );
        mk.libraries.get_mut("libgcry_a").unwrap().libadd = strs(&["libmods.a"]);
        let libraries: Libraries = IndexMap::from([
            ("libmods.a".to_string(), ":mods".to_string()),
            ("libkern.a".to_string(), ":kern".to_string()),
            ("libgcry.a".to_string(), ":gcry".to_string()),
        ]);
        let tree: Vec<TreeEntry> = vec![(String::new(), PathBuf::from("Makefile.am"), String::new(), mk)];
        let edges = link_order_edges(&tree, &libraries, &|_, _| false);
        assert_eq!(
            edges,
            IndexMap::from([
                (":mods".to_string(), strs(&[":kern", ":gcry"])),
                (":kern".to_string(), strs(&[":gcry"])),
            ])
        );
        // The kernel's sources include the modules' headers: the line's order is not the need.
        let edges = link_order_edges(&tree, &libraries, &|user, provider| {
            user == ":kern" && provider == ":mods"
        });
        assert_eq!(
            edges,
            IndexMap::from([
                (":kern".to_string(), strs(&[":mods", ":gcry"])),
                (":mods".to_string(), strs(&[":gcry"])),
            ])
        );
    }

    #[test]
    fn installed_headers_and_includes_of_read_the_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path();
        std::fs::create_dir_all(src.join("include")).unwrap();
        std::fs::create_dir_all(src.join("lib")).unwrap();
        std::fs::write(src.join("include/x.h"), "#include <stdio.h>\n # include \"sub/y.h\"\n").unwrap();
        std::fs::write(src.join("lib/z.h"), "").unwrap();
        let mk = gnulibmk::parse(
            "include_HEADERS = $(top_srcdir)/include/x.h missing.h z.h\nnoinst_HEADERS = $(srcdir)/z.h\nif FOO\n\
             include_HEADERS += other.h\nendif\n",
        );
        assert_eq!(installed_headers(&mk, "lib", src), strs(&["include/x.h", "lib/z.h"]));
        let names = includes_of(src, &strs(&["include/x.h", "lib/z.h", "nope.h"]));
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        assert_eq!(names, strs(&["stdio.h", "sub/y.h", "y.h"]));
        assert_eq!(rglob(src, ".h").len(), 2);
        assert_eq!(glob_names(src, ".h").len(), 0);
    }

    #[test]
    fn gnulib_deps_adds_and_removes_by_include_path() {
        let mut state = fresh();
        state.gnulib_libraries.push(crate::translate::GnulibLibrary {
            directory: "lib".to_string(),
            label: ":lib/gnu".to_string(),
            archive: "libgnu.a".to_string(),
            private_headers_label: ":lib/gnu_private_headers".to_string(),
        });
        // On the path through -I: added, with the private headers.
        assert_eq!(
            gnulib_deps(&state, &strs(&[":x"]), "src", &strs(&["lib"]), false, None),
            strs(&[":x", ":lib/gnu", ":lib/gnu_private_headers"])
        );
        // Linked by its own line: kept wherever the -I points.
        assert_eq!(
            gnulib_deps(
                &state,
                &strs(&[":lib/gnu", ":x"]),
                "src",
                &strs(&["include"]),
                false,
                None
            ),
            strs(&[":lib/gnu", ":x", ":lib/gnu_private_headers"])
        );
        // The fallback: no -I at all, one gnulib library.
        assert_eq!(
            gnulib_deps(&state, &[], "src", &[], true, None),
            strs(&[":lib/gnu", ":lib/gnu_private_headers"])
        );
        // `linked` decides instead of `deps` when given.
        assert_eq!(
            gnulib_deps(
                &state,
                &strs(&[":lib/gnu"]),
                "src",
                &strs(&["include"]),
                false,
                Some(&IndexSet::new())
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            gnulib_deps(&state, &strs(&[":a"]), "lib/sub", &strs(&["include"]), false, None),
            strs(&[":a", ":lib/gnu", ":lib/gnu_private_headers"])
        );
    }

    /// BIND's `bin/pkcs11`, which `SUBDIRS = ... @PKCS11_TOOLS@` enters only under
    /// `--enable-native-pkcs11`: a `subdir:` decision gates the directory's targets, and the
    /// directories below it, inside the one package the tree is.
    #[test]
    fn subdir_decisions_gate_directories_of_the_tree() {
        let entry = |directory: &str| -> TreeEntry {
            (
                directory.to_string(),
                PathBuf::from(directory).join("Makefile.in"),
                String::new(),
                gnulibmk::parse(""),
            )
        };
        let mut tree: Vec<TreeEntry> = ["", "bin/pkcs11", "bin/pkcs11/bench", "contrib/bdb", "lib/isc", "doc"]
            .into_iter()
            .map(entry)
            .collect();
        let mut decisions = dec::Decisions::from_text(
            "DECISIONS = {\n    \"subdir:bin/pkcs11\": [\":native_pkcs11_enabled\"],\n    \
             \"subdir:contrib/bdb\": decision.NEVER,\n    \"subdir:doc\": decision.MANUAL,\n}",
            "<decisions>",
        )
        .unwrap();
        let mut notes: Vec<String> = Vec::new();
        let gates = directory_gates(&mut tree, &mut decisions, &mut notes).unwrap();
        assert_eq!(
            tree.iter().map(|entry| entry.0.as_str()).collect::<Vec<_>>(),
            ["", "bin/pkcs11", "bin/pkcs11/bench", "lib/isc", "doc"]
        );
        assert_eq!(
            notes,
            strs(&[
                "bin/pkcs11/: its targets build under :native_pkcs11_enabled only (subdir:bin/pkcs11)",
                "contrib/bdb/: not converted (subdir:contrib/bdb is NEVER)",
                "doc/: its targets are defined but tagged manual (subdir:doc is MANUAL)",
            ])
        );
        let mut package = Package::new("", "");
        for name in [
            "bin/pkcs11/list",
            "bin/pkcs11/bench/sign",
            "bin/pkcs11x/other",
            "lib/isc/isc",
            "doc/tool",
        ] {
            package.after.push(Statement::Rule(Rule::new("cc_binary", name)));
        }
        for (directory, gate) in &gates {
            gate_directory(&mut package, directory, gate);
        }
        let gated: Vec<&str> = rules(&package.after)
            .filter(|rule| rule.attrs.contains_key("target_compatible_with"))
            .map(|rule| rule.name.as_str())
            .collect();
        assert_eq!(gated, ["bin/pkcs11/list", "bin/pkcs11/bench/sign"]);
        let manual: Vec<&str> = rules(&package.after)
            .filter(|rule| rule.attrs.contains_key("tags"))
            .map(|rule| rule.name.as_str())
            .collect();
        assert_eq!(manual, ["doc/tool"]);
    }

    /// BIND's `lib/dns/include/dns/enumtype.h`, which gen writes: the header library of the
    /// `-I` directory lists it beside the tree's headers.
    #[test]
    fn generated_headers_join_their_include_directory() {
        let mut package = Package::new("", "");
        let mut rule = Rule::new("cc_library", "lib_dns_include_includes");
        rule.attrs.insert(
            "hdrs".to_string(),
            AttrValue::Raw(Raw::new("native.glob([\"lib/dns/include/**/*.h\"])")),
        );
        rule.attrs
            .insert("includes".to_string(), AttrValue::from(vec!["lib/dns/include"]));
        package.after.push(Statement::Rule(rule));
        let mut state = <ProjectState as Default>::default();
        state.generated_dir_headers.insert(
            "lib/dns/include/dns".to_string(),
            strs(&["lib/dns/include/dns/enumtype.h"]),
        );
        state
            .generated_dir_headers
            .insert("lib/isc".to_string(), strs(&["lib/isc/other.h"]));
        generated_include_headers(&mut package, &state);
        generated_include_headers(&mut package, &state);
        let rule = rules(&package.after).next().unwrap();
        assert_eq!(
            rule.attrs["hdrs"].as_raw().unwrap().text,
            "native.glob([\"lib/dns/include/**/*.h\"]) + [\"lib/dns/include/dns/enumtype.h\"]"
        );
    }

    #[test]
    fn include_dir_deps_shares_header_libraries() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path();
        std::fs::create_dir_all(src.join("include/sub")).unwrap();
        std::fs::create_dir_all(src.join("empty")).unwrap();
        std::fs::write(src.join("include/sub/a.h"), "").unwrap();
        let mut package = Package::new("", "");
        let mut exports: Exports = IndexMap::new();
        let mut notes: Vec<String> = Vec::new();
        let dirs = strs(&[".", "include", "empty", "gen"]);
        let (deps, remaining) = include_dir_deps(&mut package, &dirs, src, &mut exports, &mut notes, "");
        assert_eq!(deps, strs(&[":include_includes"]));
        assert_eq!(remaining, strs(&[".", "empty", "gen"]));
        assert_eq!(exports[":include_includes"], IndexSet::from(["a.h".to_string()]));
        let rule = rules(&package.after).next().unwrap();
        assert_eq!(rule.name, "include_includes");
        assert_eq!(rule.attrs["includes"], AttrValue::from(vec!["include"]));
        assert!(rule.attrs["hdrs"].as_raw().unwrap().text.contains("\"include/**/*.h\""));
        // A second Makefile reuses the library; a subdirectory's `.` is the top_srcdir library.
        let (deps, remaining) = include_dir_deps(&mut package, &dirs, src, &mut exports, &mut notes, "lib");
        assert_eq!(deps, strs(&[":top_srcdir_headers", ":include_includes"]));
        assert_eq!(remaining, strs(&["empty", "gen"]));
        assert_eq!(rules(&package.after).count(), 2);
        assert_eq!(
            rules(&package.after).nth(1).unwrap().attrs["strip_include_prefix"],
            AttrValue::from("/")
        );
    }
}
