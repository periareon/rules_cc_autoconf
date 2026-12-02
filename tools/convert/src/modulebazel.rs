//! MODULE.bazel of a converted project, and the registry modules the output may load.

use std::path::Path;
use std::sync::{LazyLock, RwLock};

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::common::{generated_banner, module_name};
use crate::starlark::{self, Constant, ExprKind, LiteralError, StmtKind, Value};

/// A registry module the generated MODULE.bazel may declare.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Module {
    /// The module name, as `bazel_dep` spells it.
    pub name: String,
    /// The pinned registry version (empty for rules_cc_autoconf: the converter's own).
    pub version: String,
    /// `generated`: declared in every MODULE.bazel; `tool`: when the output runs its rules (bison,
    /// flex); `loaded`: when a BUILD file of the source tree, a hand-written one or the generated
    /// output loads from it.
    pub role: String,
    /// What the generated output needs the module for, for the reader of this table.
    pub why: String,
}

impl Module {
    fn new(name: &str, version: &str, role: &str, why: &str) -> Module {
        Module {
            name: name.to_string(),
            version: version.to_string(),
            role: role.to_string(),
            why: why.to_string(),
        }
    }
}

/// The one table of modules and their pinned registry versions.  Behind a lock because the CLI
/// re-pins the tool and library modules of a registry checkout to its newest versions
/// (`pin_module_version`); read it through `modules()` / `module()`.
pub static MODULES: LazyLock<RwLock<IndexMap<String, Module>>> = LazyLock::new(|| {
    RwLock::new(IndexMap::from([
        (
            "rules_cc".to_string(),
            Module::new("rules_cc", "0.2.9", "generated", "cc_library and friends"),
        ),
        (
            "platforms".to_string(),
            Module::new("platforms", "1.0.0", "generated", "the select() constraints"),
        ),
        (
            "bazel_skylib".to_string(),
            Module::new("bazel_skylib", "1.8.2", "generated", "bool_flag, write_file, diff_test"),
        ),
        (
            "bison".to_string(),
            Module::new("bison", "3.8.2.bcr.11", "tool", "yacc sources"),
        ),
        (
            "flex".to_string(),
            Module::new("flex", "2.6.4.bcr.8", "tool", "lex sources"),
        ),
        (
            "rules_license".to_string(),
            Module::new("rules_license", "1.0.0", "loaded", "tcl's compat/zlib/BUILD.bazel"),
        ),
        (
            "package_metadata".to_string(),
            Module::new(
                "package_metadata",
                "0.0.13",
                "loaded",
                "the license() of a `license:` decision",
            ),
        ),
        (
            "rules_shell".to_string(),
            Module::new("rules_shell", "0.8.0", "loaded", "sh_test in a hand-written BUILD file"),
        ),
        (
            "m4".to_string(),
            Module::new(
                "m4",
                "1.4.21.bcr.6",
                "loaded",
                "the m4 a flex/bison module's own rule runs",
            ),
        ),
        (
            "rules_cc_autoconf".to_string(),
            Module::new(
                "rules_cc_autoconf",
                "",
                "generated",
                "the rules, at the converter's version",
            ),
        ),
    ]))
});

/// A snapshot of `MODULES`, in the table's order.
pub fn modules() -> IndexMap<String, Module> {
    MODULES.read().expect("the modules table is not poisoned").clone()
}

/// `MODULES[name]`, None for a module the table does not know.
pub fn module(name: &str) -> Option<Module> {
    MODULES
        .read()
        .expect("the modules table is not poisoned")
        .get(name)
        .cloned()
}

/// `MODULES[name] = dataclasses.replace(MODULES[name], version=version)`: re-pin a module of the
/// table; false (and nothing changed) for a name the table does not know.
pub fn pin_module_version(name: &str, version: &str) -> bool {
    match MODULES
        .write()
        .expect("the modules table is not poisoned")
        .get_mut(name)
    {
        Some(module) => {
            module.version = version.to_string();
            true
        }
        None => false,
    }
}

static LOAD_REPO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:load\(\s*|[=\[(,]\s*)"@@?([A-Za-z0-9_.-]+)//"#).expect("a valid pattern"));

/// The external repositories a BUILD text loads.
pub fn load_repos(text: &str) -> IndexSet<String> {
    LOAD_REPO_RE.captures_iter(text).map(|m| m[1].to_string()).collect()
}

/// The external repositories the BUILD and .bzl files already in `src` load.
pub fn source_tree_loads(src: &Path) -> IndexSet<String> {
    let mut repos: IndexSet<String> = IndexSet::new();
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    build_files(src, &mut files);
    for path in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        repos.extend(load_repos(&String::from_utf8_lossy(&bytes)));
    }
    repos
}

/// The BUILD, BUILD.bazel and `.bzl` entries under `root` (`src.rglob("*")`), symlinked
/// directories not entered, unreadable directories skipped.
fn build_files(root: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            build_files(&path, out);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // `path.suffix == ".bzl"`: the suffix is empty for a name that is only an extension.
        let suffix_is_bzl = name.rfind('.').is_some_and(|i| i > 0 && &name[i..] == ".bzl");
        if name == "BUILD" || name == "BUILD.bazel" || suffix_is_bzl {
            out.push(path);
        }
    }
}

/// The name of a file, for a message (`path.name`).
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What a MODULE.bazel already at the destination says: the `module()` attributes besides `name`
/// and `version` (`compatibility_level`, `bazel_compatibility`, `repo_name`), as source text by
/// attribute, which the regenerated file keeps; and the source of every other top-level statement
/// the converter does not write itself (an override, a `use_extension`, a `register_toolchains`),
/// for the report.  Comments and `bazel_dep` lines are not listed: the former are the converter's
/// banner, the latter are regenerated from the conversion.
pub fn existing_module(path: &Path) -> (IndexMap<String, String>, Vec<String>) {
    if !path.is_file() {
        return (IndexMap::new(), Vec::new());
    }
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => return (IndexMap::new(), Vec::new()),
    };
    let Ok(tree) = starlark::parse(&text) else {
        return (
            IndexMap::new(),
            vec![format!(
                "{}: not read (not a Starlark subset Python parses)",
                file_name(path)
            )],
        );
    };
    let mut attrs: IndexMap<String, String> = IndexMap::new();
    let mut others: Vec<String> = Vec::new();
    for node in &tree.body {
        let call = match &node.kind {
            StmtKind::Expr(expr) => match &expr.kind {
                ExprKind::Call { func, keywords, .. } => Some((func, keywords)),
                _ => None,
            },
            _ => None,
        };
        let fn_name = call.and_then(|(func, _)| func.as_name());
        let is_constant = matches!(
            &node.kind,
            StmtKind::Expr(expr) if matches!(expr.kind, ExprKind::Constant(_))
        );
        if let Some((_, keywords)) = call
            && fn_name == Some("module")
        {
            for keyword in keywords {
                // A `**kwargs` expansion (`arg` None) names no attribute to keep.
                if let Some(arg) = &keyword.arg
                    && arg != "name"
                    && arg != "version"
                {
                    attrs.insert(
                        arg.clone(),
                        starlark::get_source_segment(&text, keyword.value.pos)
                            .unwrap_or_default()
                            .to_string(),
                    );
                }
            }
        } else if fn_name == Some("bazel_dep") || is_constant {
            continue;
        } else {
            let segment = starlark::get_source_segment(&text, node.pos).unwrap_or_default();
            let first = segment.split('\n').next().unwrap_or_default();
            others.push(format!("{first}{}", if segment.contains('\n') { " ..." } else { "" }));
        }
    }
    (attrs, others)
}

/// Module -> version of the `bazel_dep(...)` lines of a MODULE.bazel; empty when there is no
/// file, or it is not a Starlark subset Python parses.
pub fn bazel_dep_versions(path: &Path) -> IndexMap<String, String> {
    if !path.is_file() {
        return IndexMap::new();
    }
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => return IndexMap::new(),
    };
    let Ok(tree) = starlark::parse(&text) else {
        return IndexMap::new();
    };
    let mut out: IndexMap<String, String> = IndexMap::new();
    for node in &tree.body {
        let StmtKind::Expr(expr) = &node.kind else {
            continue;
        };
        let ExprKind::Call { func, keywords, .. } = &expr.kind else {
            continue;
        };
        if func.as_name() != Some("bazel_dep") {
            continue;
        }
        // `{keyword.arg: keyword.value}`: a repeated keyword's last value wins.
        let mut by_arg: IndexMap<Option<&str>, &starlark::Expr> = IndexMap::new();
        for keyword in keywords {
            by_arg.insert(keyword.arg.as_deref(), &keyword.value);
        }
        let string_of = |arg: &str| match by_arg.get(&Some(arg)) {
            Some(starlark::Expr {
                kind: ExprKind::Constant(Constant::Str(s)),
                ..
            }) => Some(s.clone()),
            _ => None,
        };
        if let (Some(name), Some(version)) = (string_of("name"), string_of("version")) {
            out.insert(name, version);
        }
    }
    out
}

/// `7.4.0` -> (7, 4, 0); a non-numeric component counts as 0 (a `-pre` suffix).
fn version_key(version: &str) -> Vec<u128> {
    version
        .split('.')
        .map(|part| {
            if !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) {
                part.parse::<u128>().unwrap_or(0)
            } else {
                0
            }
        })
        .collect()
}

/// Python's `str()` of a literal value, for an entry of `bazel_compatibility` that is not a
/// string.
fn value_str(value: &Value) -> String {
    match value {
        Value::Str(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::None => "None".to_string(),
        Value::List(items) => format!("[{}]", items.iter().map(value_repr).collect::<Vec<_>>().join(", ")),
        Value::Tuple(items) if items.len() == 1 => format!("({},)", value_repr(&items[0])),
        Value::Tuple(items) => format!("({})", items.iter().map(value_repr).collect::<Vec<_>>().join(", ")),
        Value::Dict(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(k, v)| format!("{}: {}", value_repr(k), value_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Python's `repr()` of a literal value.
fn value_repr(value: &Value) -> String {
    match value {
        Value::Str(s) => starlark::python_repr(s),
        other => value_str(other),
    }
}

/// `list(value)`: the entries of a `bazel_compatibility` literal (a string iterates its
/// characters, a dict its keys); a `TypeError` for anything else, as the Python raises.
fn iterate(value: Value) -> Result<Vec<Value>, LiteralError> {
    match value {
        Value::List(items) | Value::Tuple(items) => Ok(items),
        Value::Str(s) => Ok(s.chars().map(|c| Value::Str(c.to_string())).collect()),
        Value::Dict(items) => Ok(items.into_iter().map(|(k, _)| k).collect()),
        Value::Int(_) => Err(LiteralError("'int' object is not iterable".to_string())),
        Value::Bool(_) => Err(LiteralError("'bool' object is not iterable".to_string())),
        Value::None => Err(LiteralError("'NoneType' object is not iterable".to_string())),
    }
}

/// `module_attrs` with `bazel_compatibility` at least `floor` (the `>=` the rules' own
/// MODULE.bazel declares, `7.4.0`): a kept `>=` below it is raised, none adds it, and the other
/// constraints (`<`, `-`) and a higher floor stay.  Also what changed, for the report, or None.
/// The entries the hand-written originals declared (`>=7.2.1`) predate the attribute types the
/// rules use now, and a consumer on such a Bazel gets a Starlark traceback instead of the
/// resolver's "not compatible" message.  An attribute text that is not a literal is the error
/// `ast.literal_eval` raises.
#[allow(clippy::type_complexity)]
pub fn with_bazel_floor(
    module_attrs: &IndexMap<String, String>,
    floor: Option<&str>,
) -> Result<(IndexMap<String, String>, Option<String>), LiteralError> {
    let Some(floor) = floor else {
        return Ok((module_attrs.clone(), None));
    };
    let text = module_attrs.get("bazel_compatibility").filter(|t| !t.is_empty());
    let entries: Vec<Value> = match text {
        Some(text) => iterate(starlark::literal_eval(text)?)?,
        None => Vec::new(),
    };
    let is_floor = |entry: &Value| entry.as_str().is_some_and(|s| s.starts_with(">="));
    let floors: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry.as_str().and_then(|s| s.strip_prefix(">=")))
        .collect();
    // `max(..., key=_version_key)`: the first of the highest.
    let mut highest = "";
    let mut highest_key: Vec<u128> = Vec::new();
    for (i, candidate) in floors.iter().chain(std::iter::once(&floor)).enumerate() {
        let key = version_key(candidate);
        if i == 0 || key > highest_key {
            highest = candidate;
            highest_key = key;
        }
    }
    if floors == [highest] {
        return Ok((module_attrs.clone(), None));
    }
    let mut merged: Vec<String> = vec![format!(">={highest}")];
    merged.extend(entries.iter().filter(|entry| !is_floor(entry)).map(value_str));
    let rendered = format!(
        "[{}]",
        merged
            .iter()
            .map(|entry| format!("\"{entry}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let was = match text {
        Some(text) => format!("was `{text}`"),
        None => "was not declared".to_string(),
    };
    let note = format!("`bazel_compatibility = {rendered}` ({was}): rules_cc_autoconf needs Bazel {highest}");
    let mut out = module_attrs.clone();
    out.insert("bazel_compatibility".to_string(), rendered);
    Ok((out, Some(note)))
}

/// The keyword arguments of `module_bazel` the Python defaults: all empty / None.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModuleBazelOptions {
    /// The bison / flex modules whose rules generate parsers or scanners (keys of `MODULES`).
    pub tools: Vec<String>,
    /// The command the banner names; None for `DEFAULT_COMMAND`.
    pub command: Option<String>,
    /// The modules the source tree's own BUILD files load (keys of `MODULES` with the `loaded`
    /// role).
    pub source_modules: Vec<String>,
    /// Registry library -> version, for the libraries the configure script finds or the Makefiles
    /// link.
    pub external_modules: IndexMap<String, String>,
    /// The attributes a MODULE.bazel already at the destination gave `module()` besides name and
    /// version (`existing_module`), kept as written.
    pub module_attrs: IndexMap<String, String>,
}

/// The MODULE.bazel of a converted project: the banner, module(), the rules_cc_autoconf dep (with
/// a local_path_override under --dev), rules_cc and platforms, bazel_skylib when flags are
/// emitted, the bison / flex modules when parsers or scanners are generated, and the modules the
/// source tree's own BUILD files load (`source_modules`, keys of MODULES with the `loaded` role).
/// `module_attrs` are the attributes a MODULE.bazel already at the destination gave `module()`
/// besides name and version (`existing_module`), kept as written.
pub fn module_bazel(
    name: &str,
    version: &str,
    rules_version: &str,
    dev_override: Option<&str>,
    flags: bool,
    options: &ModuleBazelOptions,
) -> String {
    let mut lines = vec![
        generated_banner(
            format!("{name} {version}").trim(),
            "MODULE.bazel",
            options.command.as_deref(),
        ),
        String::new(),
        "module(".to_string(),
        format!("    name = \"{}\",", module_name(name)),
        format!(
            "    version = \"{}\",",
            if version.is_empty() { "0.0.0" } else { version }
        ),
    ];
    // buildifier's order
    let mut attrs: Vec<(&String, &String)> = options.module_attrs.iter().collect();
    attrs.sort();
    lines.extend(attrs.iter().map(|(attr, text)| format!("    {attr} = {text},")));
    lines.extend([
        ")".to_string(),
        String::new(),
        format!("bazel_dep(name = \"rules_cc_autoconf\", version = \"{rules_version}\")"),
    ]);
    if let Some(dev_override) = dev_override.filter(|d| !d.is_empty()) {
        lines.extend([
            "local_path_override(".to_string(),
            "    module_name = \"rules_cc_autoconf\",".to_string(),
            format!("    path = \"{dev_override}\","),
            ")".to_string(),
        ]);
    }
    lines.extend([dep_line("rules_cc"), dep_line("platforms")]);
    if flags {
        lines.push(dep_line("bazel_skylib"));
    }
    if !options.tools.is_empty() {
        lines.push(String::new());
        lines.push("# The BCR modules whose bison() / flex() rules generate the parsers and scanners.".to_string());
        lines.extend(options.tools.iter().map(|tool| dep_line(tool)));
    }
    if !options.external_modules.is_empty() {
        lines.push(String::new());
        lines.push("# Registry libraries the configure script finds (AC_CHECK_LIB, AC_SEARCH_LIBS) or the".to_string());
        lines.push("# Makefiles link; their targets are deps of what links them.".to_string());
        let mut external: Vec<(&String, &String)> = options.external_modules.iter().collect();
        external.sort();
        lines.extend(
            external
                .iter()
                .map(|(module, version)| format!("bazel_dep(name = \"{module}\", version = \"{version}\")")),
        );
    }
    if !options.source_modules.is_empty() {
        lines.push(String::new());
        lines.push(
            "# Modules the BUILD files shipped in the source tree, or the hand-written BUILD files, load.".to_string(),
        );
        lines.extend(options.source_modules.iter().map(|r| dep_line(r)));
    }
    format!("{}\n", lines.join("\n"))
}

/// The `bazel_dep(...)` line of a module of `MODULES`, at the pinned version.  `name` is a key of
/// the table (the Python's `KeyError` otherwise).
pub fn dep_line(name: &str) -> String {
    let module = module(name).unwrap_or_else(|| panic!("a module of MODULES, not {name:?}"));
    format!(
        "bazel_dep(name = \"{}\", version = \"{}\")",
        module.name, module.version
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn attrs(items: &[(&str, &str)]) -> IndexMap<String, String> {
        items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn test_module_entry_is_kept_and_the_rest_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("MODULE.bazel");
        fs::write(
            &path,
            "\"\"\"A hand-written module.\"\"\"\n\nmodule(\n    name = \"foo\",\n    version = \"1.2.bcr.3\",\n    \
             compatibility_level = 1,\n    bazel_compatibility = [\">=7.0.0\"],\n)\n\n\
             bazel_dep(name = \"rules_cc\", version = \"0.1.0\")\nbazel_dep(name = \"zlib\", version = \"1.3.1\")\n\n\
             single_version_override(\n    module_name = \"zlib\",\n    version = \"1.3.1\",\n)\n\n\
             register_toolchains(\"//:all\")\n",
        )
        .unwrap();
        let (kept, others) = existing_module(&path);
        assert_eq!(
            kept,
            attrs(&[("compatibility_level", "1"), ("bazel_compatibility", "[\">=7.0.0\"]")])
        );
        assert_eq!(
            others,
            vec![
                "single_version_override( ...".to_string(),
                "register_toolchains(\"//:all\")".to_string()
            ]
        );
        let options = ModuleBazelOptions {
            module_attrs: kept,
            ..Default::default()
        };
        let text = module_bazel("foo", "1.2.bcr.3", "0.28.0", None, false, &options);
        assert!(text.contains(
            "module(\n    name = \"foo\",\n    version = \"1.2.bcr.3\",\n    bazel_compatibility = [\">=7.0.0\"],\n    \
             compatibility_level = 1,\n)"
        ));
        assert_eq!(
            existing_module(&tmp.path().join("missing")),
            (IndexMap::new(), Vec::new())
        );
    }

    #[test]
    fn test_bazel_floor_follows_the_rules() {
        // A kept `>=` below the rules' floor is raised, none is added, a higher one and the other
        // constraints stay; the change is reported, an unchanged value is not.
        let (raised, note) =
            with_bazel_floor(&attrs(&[("bazel_compatibility", "[\">=7.2.1\"]")]), Some("7.4.0")).unwrap();
        assert_eq!(raised, attrs(&[("bazel_compatibility", "[\">=7.4.0\"]")]));
        assert_eq!(
            note.as_deref(),
            Some("`bazel_compatibility = [\">=7.4.0\"]` (was `[\">=7.2.1\"]`): rules_cc_autoconf needs Bazel 7.4.0")
        );
        let (added, note) = with_bazel_floor(&attrs(&[("compatibility_level", "1")]), Some("7.4.0")).unwrap();
        assert_eq!(
            added,
            attrs(&[("compatibility_level", "1"), ("bazel_compatibility", "[\">=7.4.0\"]")])
        );
        assert!(note.is_some_and(|n| n.contains("was not declared")));
        let (kept, note) = with_bazel_floor(
            &attrs(&[("bazel_compatibility", "[\">=8.0.0\", \"<10\"]")]),
            Some("7.4.0"),
        )
        .unwrap();
        assert_eq!(
            (kept, note),
            (attrs(&[("bazel_compatibility", "[\">=8.0.0\", \"<10\"]")]), None)
        );
        let (merged, note) = with_bazel_floor(
            &attrs(&[("bazel_compatibility", "[\"<10\", \">=7.2.1\"]")]),
            Some("7.4.0"),
        )
        .unwrap();
        assert_eq!(
            (merged["bazel_compatibility"].as_str(), note.is_some()),
            ("[\">=7.4.0\", \"<10\"]", true)
        );
        assert_eq!(
            with_bazel_floor(&attrs(&[("bazel_compatibility", "[\">=7.2.1\"]")]), None).unwrap(),
            (attrs(&[("bazel_compatibility", "[\">=7.2.1\"]")]), None)
        );
        let options = ModuleBazelOptions {
            module_attrs: raised,
            ..Default::default()
        };
        let text = module_bazel("foo", "1.2.bcr.3", "0.34.0", None, false, &options);
        assert!(text.contains("    bazel_compatibility = [\">=7.4.0\"],\n"));
    }

    #[test]
    fn test_bazel_dep_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("MODULE.bazel");
        fs::write(
            &path,
            "module(name = \"ppp\", version = \"2.5.2.bcr.1\")\n\
             bazel_dep(name = \"rules_cc_autoconf\", version = \"0.31.0\")\n\
             bazel_dep(name = \"openssl\", version = \"3.5.5.bcr.4\")\n\
             bazel_dep(name = \"rules_shell\", version = \"0.8.0\", dev_dependency = True)\n",
        )
        .unwrap();
        assert_eq!(
            bazel_dep_versions(&path),
            attrs(&[
                ("rules_cc_autoconf", "0.31.0"),
                ("openssl", "3.5.5.bcr.4"),
                ("rules_shell", "0.8.0"),
            ])
        );
        assert_eq!(bazel_dep_versions(&tmp.path().join("missing")), attrs(&[]));
    }

    #[test]
    fn test_load_repos() {
        let mut found: Vec<String> = load_repos(
            "load(\"@rules_cc//cc:defs.bzl\", \"cc_library\")\nload( \"@@bazel_skylib//lib:x.bzl\", \"y\")\n\
             foo(deps = [\"@zlib//:z\", \"@a_b.c-d//x\"], x = [\n\"@q//:r\"], y=(\"@t//:u\",))\n\"@notme//x\"\n\
             load(\"//local:x.bzl\", \"z\")",
        )
        .into_iter()
        .collect();
        found.sort();
        assert_eq!(found, ["a_b.c-d", "bazel_skylib", "q", "rules_cc", "t", "zlib"]);
    }

    #[test]
    fn test_version_key() {
        assert_eq!(version_key("7.4.0"), vec![7, 4, 0]);
        assert_eq!(version_key("8.0.0-pre.1"), vec![8, 0, 0, 1]);
        assert_eq!(version_key(""), vec![0]);
        assert_eq!(version_key("7"), vec![7]);
        assert_eq!(version_key("1.2.bcr.3"), vec![1, 2, 0, 3]);
    }

    #[test]
    fn test_with_bazel_floor_edges() {
        let floor = |text: &str, floor: &str| with_bazel_floor(&attrs(&[("bazel_compatibility", text)]), Some(floor));
        assert_eq!(
            floor("[\">=7.4.0\"]", "7.4.0").unwrap(),
            (attrs(&[("bazel_compatibility", "[\">=7.4.0\"]")]), None)
        );
        assert_eq!(
            floor("[\">=7.4\", \"-8.1.0\"]", "7.4.0").unwrap(),
            (
                attrs(&[("bazel_compatibility", "[\">=7.4.0\", \"-8.1.0\"]")]),
                Some(
                    "`bazel_compatibility = [\">=7.4.0\", \"-8.1.0\"]` (was `[\">=7.4\", \"-8.1.0\"]`): \
                     rules_cc_autoconf needs Bazel 7.4.0"
                        .to_string()
                )
            )
        );
        assert_eq!(
            floor("[\">=7.4.0\", \">=7.2.1\"]", "7.4.0").unwrap(),
            (
                attrs(&[("bazel_compatibility", "[\">=7.4.0\"]")]),
                Some(
                    "`bazel_compatibility = [\">=7.4.0\"]` (was `[\">=7.4.0\", \">=7.2.1\"]`): rules_cc_autoconf \
                     needs Bazel 7.4.0"
                        .to_string()
                )
            )
        );
        assert_eq!(
            floor("[]", "7.4.0").unwrap(),
            (
                attrs(&[("bazel_compatibility", "[\">=7.4.0\"]")]),
                Some(
                    "`bazel_compatibility = [\">=7.4.0\"]` (was `[]`): rules_cc_autoconf needs Bazel 7.4.0".to_string()
                )
            )
        );
        assert_eq!(
            with_bazel_floor(&IndexMap::new(), Some("8.0.0-pre.1")).unwrap(),
            (
                attrs(&[("bazel_compatibility", "[\">=8.0.0-pre.1\"]")]),
                Some(
                    "`bazel_compatibility = [\">=8.0.0-pre.1\"]` (was not declared): rules_cc_autoconf needs Bazel \
                     8.0.0-pre.1"
                        .to_string()
                )
            )
        );
        assert_eq!(
            floor("[\">=7.4.0-pre\"]", "7.4.0").unwrap(),
            (attrs(&[("bazel_compatibility", "[\">=7.4.0-pre\"]")]), None)
        );
        assert_eq!(
            floor("(\">=7.4.0\",)", "7.4.0").unwrap(),
            (attrs(&[("bazel_compatibility", "(\">=7.4.0\",)")]), None)
        );
        assert_eq!(
            floor("[\">=7.4.0\", 5]", "7.4.0").unwrap(),
            (attrs(&[("bazel_compatibility", "[\">=7.4.0\", 5]")]), None)
        );
        assert!(floor("x + 1", "7.4.0").is_err());
    }

    #[test]
    fn test_module_bazel_full() {
        assert_eq!(
            module_bazel(
                "foo",
                "1.2.bcr.3",
                "0.28.0",
                None,
                false,
                &ModuleBazelOptions::default()
            ),
            "###############################################################################\n# @generated\n\
             # DO NOT MODIFY: foo 1.2.bcr.3's MODULE.bazel, generated by rules_cc_autoconf\n\
             # from configure.ac and the Makefile.am files with the choices in\n\
             # decisions.bzl. To regenerate, from a clone of rules_cc_autoconf:\n#\n\
             #     bazel run //tools/convert -- convert --src <sources> --out <this directory>\n#\n\
             # https://periareon.github.io/rules_cc_autoconf/convert.html\n\
             ###############################################################################\n\n\
             module(\n    name = \"foo\",\n    version = \"1.2.bcr.3\",\n)\n\n\
             bazel_dep(name = \"rules_cc_autoconf\", version = \"0.28.0\")\n\
             bazel_dep(name = \"rules_cc\", version = \"0.2.9\")\nbazel_dep(name = \"platforms\", version = \"1.0.0\")\n"
        );
        let options = ModuleBazelOptions {
            tools: vec!["bison".to_string(), "flex".to_string()],
            command: Some("cmd".to_string()),
            source_modules: vec!["rules_shell".to_string()],
            external_modules: attrs(&[("zlib", "1.3.1"), ("gmp", "6.3.0")]),
            module_attrs: attrs(&[("compatibility_level", "1"), ("bazel_compatibility", "[\">=7.0.0\"]")]),
        };
        assert_eq!(
            module_bazel("GNU Foo", "", "0.28.0", Some("../.."), true, &options),
            "###############################################################################\n# @generated\n\
             # DO NOT MODIFY: GNU Foo's MODULE.bazel, generated by rules_cc_autoconf from\n\
             # configure.ac and the Makefile.am files with the choices in decisions.bzl. To\n\
             # regenerate, from a clone of rules_cc_autoconf:\n#\n#     cmd\n#\n\
             # https://periareon.github.io/rules_cc_autoconf/convert.html\n\
             ###############################################################################\n\n\
             module(\n    name = \"gnu_foo\",\n    version = \"0.0.0\",\n    bazel_compatibility = [\">=7.0.0\"],\n    \
             compatibility_level = 1,\n)\n\nbazel_dep(name = \"rules_cc_autoconf\", version = \"0.28.0\")\n\
             local_path_override(\n    module_name = \"rules_cc_autoconf\",\n    path = \"../..\",\n)\n\
             bazel_dep(name = \"rules_cc\", version = \"0.2.9\")\nbazel_dep(name = \"platforms\", version = \"1.0.0\")\n\
             bazel_dep(name = \"bazel_skylib\", version = \"1.8.2\")\n\n\
             # The BCR modules whose bison() / flex() rules generate the parsers and scanners.\n\
             bazel_dep(name = \"bison\", version = \"3.8.2.bcr.11\")\nbazel_dep(name = \"flex\", version = \"2.6.4.bcr.8\")\n\n\
             # Registry libraries the configure script finds (AC_CHECK_LIB, AC_SEARCH_LIBS) or the\n\
             # Makefiles link; their targets are deps of what links them.\n\
             bazel_dep(name = \"gmp\", version = \"6.3.0\")\nbazel_dep(name = \"zlib\", version = \"1.3.1\")\n\n\
             # Modules the BUILD files shipped in the source tree, or the hand-written BUILD files, load.\n\
             bazel_dep(name = \"rules_shell\", version = \"0.8.0\")\n"
        );
        assert_eq!(
            dep_line("rules_cc_autoconf"),
            "bazel_dep(name = \"rules_cc_autoconf\", version = \"\")"
        );
        assert_eq!(dep_line("m4"), "bazel_dep(name = \"m4\", version = \"1.4.21.bcr.6\")");
    }

    #[test]
    fn test_modules_table() {
        let table = modules();
        assert_eq!(
            table.keys().collect::<Vec<_>>(),
            [
                "rules_cc",
                "platforms",
                "bazel_skylib",
                "bison",
                "flex",
                "rules_license",
                "package_metadata",
                "rules_shell",
                "m4",
                "rules_cc_autoconf",
            ]
        );
        assert_eq!(
            module("bison"),
            Some(Module::new("bison", "3.8.2.bcr.11", "tool", "yacc sources"))
        );
        assert_eq!(module("nope"), None);
        assert!(!pin_module_version("nope", "1"));
    }

    #[test]
    fn test_existing_module_statements() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("MODULE.bazel");
        fs::write(
            &path,
            "\"\"\"Doc.\"\"\"\n# comment\nload(\"@foo//:x.bzl\", \"y\")\n\
             module(name = \"foo\", version = \"1\", repo_name = \"f\", **extra)\n\
             bazel_dep(name = \"a\", version = \"1\")\nbazel_dep(name = \"b\", version = 2)\nbazel_dep(name = \"c\")\n\
             bazel_dep(version = \"3\", name = \"d\")\nx = 1\nif True:\n    pass\n\
             ext = use_extension(\n    \"@x//:y.bzl\",\n    \"z\",\n)\nuse_repo(ext, \"w\"); register_toolchains(\"//:t\")\n\
             foo.bar()\n\"a string\"\n",
        )
        .unwrap();
        assert_eq!(
            existing_module(&path),
            (
                attrs(&[("repo_name", "\"f\"")]),
                vec![
                    "load(\"@foo//:x.bzl\", \"y\")".to_string(),
                    "x = 1".to_string(),
                    "if True: ...".to_string(),
                    "ext = use_extension( ...".to_string(),
                    "use_repo(ext, \"w\")".to_string(),
                    "register_toolchains(\"//:t\")".to_string(),
                    "foo.bar()".to_string(),
                ]
            )
        );
        assert_eq!(bazel_dep_versions(&path), attrs(&[("a", "1"), ("d", "3")]));
        fs::write(&path, "module(\n").unwrap();
        assert_eq!(
            existing_module(&path),
            (
                IndexMap::new(),
                vec!["MODULE.bazel: not read (not a Starlark subset Python parses)".to_string()]
            )
        );
        assert_eq!(bazel_dep_versions(&path), attrs(&[]));
        fs::write(
            &path,
            "module(name = 'q', version = '2', compatibility_level = 3, bazel_compatibility = [\n  '>=7',\n])\n",
        )
        .unwrap();
        assert_eq!(
            existing_module(&path),
            (
                attrs(&[("compatibility_level", "3"), ("bazel_compatibility", "[\n  '>=7',\n]")]),
                Vec::new()
            )
        );
    }

    #[test]
    fn test_source_tree_loads() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("sub")).unwrap();
        fs::write(tmp.path().join("sub/BUILD"), "load(\"@a//:x.bzl\", \"y\")\n").unwrap();
        fs::write(tmp.path().join("sub/BUILD.bazel"), "cc_library(deps = [\"@b//:z\"])\n").unwrap();
        fs::write(tmp.path().join("x.bzl"), "load(\"@c//:x.bzl\", \"y\")\n").unwrap();
        fs::write(tmp.path().join("BUILD.txt"), "load(\"@d//:x.bzl\", \"y\")\n").unwrap();
        let mut found: Vec<String> = source_tree_loads(tmp.path()).into_iter().collect();
        found.sort();
        assert_eq!(found, ["a", "b", "c"]);
    }
}
