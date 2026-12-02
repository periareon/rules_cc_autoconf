//! Render a conversion as a Bazel Central Registry module entry.
//!
//! Layout (what `bazel_dep` consumers and the BCR presubmit expect):
//!
//! ```text
//! modules/<name>/metadata.json
//! modules/<name>/<version>/MODULE.bazel
//! modules/<name>/<version>/source.json
//! modules/<name>/<version>/presubmit.yml
//! modules/<name>/<version>/overlay/BUILD.bazel
//! modules/<name>/<version>/overlay/MODULE.bazel
//! ```
//!
//! The overlay only adds files on top of the release archive; `source.json` records the archive
//! and the integrity of every overlay file.  Hand-written files (a tests package, a `.bzl`
//! BUILD.bazel loads) live in the overlay beside the generated ones: the converter owns only the
//! files that carry its mark (`ownership`), and the overlay map lists what is on disk, as the
//! registry's own integrity tool does.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::Value;

use crate::libraries::upstream_version;
use crate::modulebazel;
use crate::ownership;
use crate::source::integrity;

/// The presubmit of a new entry, a `str.format` template: `{name}` is the module, the doubled
/// braces of `${{ platform }}` render as one.
pub const PRESUBMIT: &str = "\
matrix:
  platform:
    - debian11
    - macos
    - macos_arm64
    - ubuntu2004
    - windows
  bazel:
    - 7.x
    - 8.x
tasks:
  verify_targets:
    name: Verify build targets
    platform: ${{ platform }}
    bazel: ${{ bazel }}
    build_targets:
      - '@{name}//:all'
";

/// The GNU archive URL prefix whose entries list the project mirrors too.
pub const GNU_FTP: &str = "https://ftp.gnu.org/gnu/";
/// The mirror prefixes a GNU entry's `mirror_urls` substitute for `GNU_FTP`.
pub const GNU_MIRRORS: [&str; 2] = ["https://ftpmirror.gnu.org/gnu/", "https://mirrors.kernel.org/gnu/"];

/// What this module raises: the Python's `ValueError` of `entry` / `vendored_entry`, the
/// `TypeError` of a JSON document that is not an object, the JSON decoder's and the file
/// system's errors, and `ownership`'s conflicts.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// `--bcr-entry` does not name `modules/<name>/<version>`.
    #[error("--bcr-entry must name a registry's modules/<name>/<version> directory, not {}", directory.display())]
    NotRegistryEntry {
        /// The resolved directory given.
        directory: PathBuf,
    },
    /// `--http-archive-entry` names a registry entry.
    #[error("{} is a registry entry: use --bcr-entry", directory.display())]
    RegistryEntry {
        /// The resolved directory given.
        directory: PathBuf,
    },
    /// A `source.json` or `metadata.json` whose top level is not an object.
    #[error("{} is not a JSON object", path.display())]
    NotObject {
        /// The document.
        path: PathBuf,
    },
    /// A `source.json` or `metadata.json` that is not JSON.
    #[error("{}: {source}", path.display())]
    Json {
        /// The document.
        path: PathBuf,
        /// The decoder's error.
        source: serde_json::Error,
    },
    /// A `metadata.json` whose `versions` is not a list (the Python's `AttributeError`).
    #[error("{}: \"versions\" is not a list", path.display())]
    VersionsNotAList {
        /// The document.
        path: PathBuf,
    },
    /// A file could not be read or written.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The system's error.
        source: io::Error,
    },
    /// `ownership.sync` refused to overwrite a hand-written file, or failed on the file system.
    #[error(transparent)]
    Ownership(#[from] ownership::Error),
}

fn at<T>(result: io::Result<T>, path: &Path) -> Result<T, Error> {
    result.map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// A module version's `source.json`: the release archive and what the registry lays over it.
/// The archive keys are always there; a registry entry adds the overlay map and, when it has
/// some, the patches and the mirror URLs (a vendored entry has the archive keys only).
///
/// The Python is a `TypedDict` over what `json.loads` returned, read with `.get`: a document
/// missing a key loads here as `None` in that field, as the Python's `.get` would answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SourceJson {
    /// The release archive's URL.
    pub url: Option<String>,
    /// The archive's SRI integrity.
    pub integrity: Option<String>,
    /// The directory prefix stripped from the archive.
    pub strip_prefix: Option<String>,
    /// The mirrors tried when `url` is unreachable (a GNU entry).
    pub mirror_urls: Option<Vec<String>>,
    /// Overlay file -> its integrity.
    pub overlay: Option<IndexMap<String, String>>,
    /// Patch file -> its integrity.
    pub patches: Option<IndexMap<String, String>>,
    /// The `-p` level of the patches, kept from an existing document (the registry's default is 0).
    pub patch_strip: Option<Value>,
}

impl SourceJson {
    /// The document's fields, as the Python reads them with `.get`: a key of another type than
    /// the `TypedDict` declares reads as absent.
    fn from_map(map: &serde_json::Map<String, Value>) -> SourceJson {
        let string = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
        let string_list = |key: &str| {
            map.get(key).and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
        };
        let string_map = |key: &str| {
            map.get(key).and_then(Value::as_object).map(|object| {
                object
                    .iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect::<IndexMap<_, _>>()
            })
        };
        SourceJson {
            url: string("url"),
            integrity: string("integrity"),
            strip_prefix: string("strip_prefix"),
            mirror_urls: string_list("mirror_urls"),
            overlay: string_map("overlay"),
            patches: string_map("patches"),
            patch_strip: map.get("patch_strip").cloned(),
        }
    }
}

/// `modules/<name>/metadata.json`: the registry's document as loaded.  The converter reads or
/// writes `homepage`, `maintainers`, `repository`, `versions` and `yanked_versions`; an existing
/// file keeps its other keys, `json.dumps` writes back what was loaded.
pub type Metadata = serde_json::Map<String, Value>;

/// The directory a module's kept files live in: a registry entry, `modules/<name>/<version>`
/// (`--bcr-entry`), or a vendored one, `3rdparty/<name>` (`--http-archive-entry`).  Both hold
/// `decisions.bzl` and, once written, `source.json`; the module's hand-written BUILD files live
/// in the overlay beside the generated `autoconf.bzl` files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The entry directory, resolved.
    pub directory: PathBuf,
    /// The module name: the `<name>` of the path.
    pub name: String,
    /// The registry version; None for a vendored entry.
    pub version: Option<String>,
    /// The registry checkout, the directory holding `modules/`; None for a vendored entry.
    pub registry: Option<PathBuf>,
    /// `source.json` when the entry has one (a regeneration): its `url`, `integrity`, `strip_prefix`.
    pub source: Option<SourceJson>,
}

impl Entry {
    /// The entry's `decisions.bzl`.
    pub fn decisions(&self) -> PathBuf {
        self.directory.join("decisions.bzl")
    }

    /// The module's files: `overlay/` of a registry entry, the entry itself for a vendored one.
    pub fn overlay(&self) -> PathBuf {
        if self.version.is_some() {
            self.directory.join("overlay")
        } else {
            self.directory.clone()
        }
    }
}

/// `json.loads(path.read_text())`, asserted to be an object.
fn load_object(path: &Path) -> Result<serde_json::Map<String, Value>, Error> {
    let bytes = at(fs::read(path), path)?;
    let text = String::from_utf8_lossy(&bytes);
    let loaded: Value = serde_json::from_str(&text).map_err(|source| Error::Json {
        path: path.to_path_buf(),
        source,
    })?;
    match loaded {
        Value::Object(map) => Ok(map),
        _ => Err(Error::NotObject {
            path: path.to_path_buf(),
        }),
    }
}

/// The entry's `source.json`; None when the entry has none yet (a first run).
fn source_json(directory: &Path) -> Result<Option<SourceJson>, Error> {
    let path = directory.join("source.json");
    if !path.is_file() {
        return Ok(None);
    }
    // json.loads is untyped: this is where the document's shape is asserted, not checked key by
    // key (the registry's own tooling validates its entries).
    Ok(Some(SourceJson::from_map(&load_object(&path)?)))
}

/// `modules/<name>/metadata.json` of the registry; None when the registry has no such module.
fn metadata(registry: &Path, name: &str) -> Result<Option<Metadata>, Error> {
    let path = registry.join("modules").join(name).join("metadata.json");
    if !path.is_file() {
        return Ok(None);
    }
    // As in source_json: json.loads is untyped, and the registry validates the document.
    Ok(Some(load_object(&path)?))
}

/// Python's `Path.parent`: the path itself at the root.
fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// Python's `Path.name`: empty at the root.
fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The registry entry at `directory`; its name and version come from the path.
/// The absolute, normalized form of `path` (the converter never canonicalizes, see `paths`).
fn resolve(path: &Path) -> PathBuf {
    autotools::paths::absolute(path)
}

pub fn entry(directory: &Path) -> Result<Entry, Error> {
    let directory = resolve(directory);
    if name_of(parent(parent(&directory))) != "modules" {
        return Err(Error::NotRegistryEntry { directory });
    }
    let source = source_json(&directory)?;
    Ok(Entry {
        name: name_of(parent(&directory)),
        version: Some(name_of(&directory)),
        registry: Some(parent(parent(parent(&directory))).to_path_buf()),
        source,
        directory,
    })
}

/// The vendored entry at `directory` (`3rdparty/<name>`); the module is named after it.
pub fn vendored_entry(directory: &Path) -> Result<Entry, Error> {
    let directory = resolve(directory);
    if name_of(parent(&directory)) == "modules" || name_of(parent(parent(&directory))) == "modules" {
        return Err(Error::RegistryEntry { directory });
    }
    let source = source_json(&directory)?;
    Ok(Entry {
        name: name_of(&directory),
        version: None,
        registry: None,
        source,
        directory,
    })
}

/// The non-yanked versions `modules/<name>/metadata.json` lists, in publication order.
fn published(registry: &Path, name: &str) -> Result<Vec<String>, Error> {
    let Some(metadata) = metadata(registry, name)? else {
        return Ok(Vec::new());
    };
    let yanked: Vec<&str> = metadata
        .get("yanked_versions")
        .and_then(Value::as_object)
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    Ok(metadata
        .get("versions")
        .and_then(Value::as_array)
        .map(|versions| {
            versions
                .iter()
                .filter_map(Value::as_str)
                .filter(|v| !yanked.contains(v))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default())
}

/// Module -> version the entry's MODULE.bazel pins or, for a fresh `.bcr.N` that has none
/// yet, its predecessor's: the newest published version of the module other than the entry's
/// own.  What a regeneration keeps a dependency's upstream release from: ppp 2.5.2.bcr.1 pins
/// openssl 3.5.5, and its re-cut stays there although the library table moved to 4.0.1.
pub fn entry_pins(entry: &Entry) -> Result<IndexMap<String, String>, Error> {
    let pins = modulebazel::bazel_dep_versions(&entry.directory.join("MODULE.bazel"));
    let Some(registry) = entry.registry.as_ref().filter(|_| pins.is_empty()) else {
        return Ok(pins);
    };
    let previous: Vec<String> = published(registry, &entry.name)?
        .into_iter()
        .filter(|v| Some(v) != entry.version.as_ref())
        .collect();
    let Some(last) = previous.last() else {
        return Ok(IndexMap::new());
    };
    Ok(modulebazel::bazel_dep_versions(
        &registry
            .join("modules")
            .join(&entry.name)
            .join(last)
            .join("MODULE.bazel"),
    ))
}

/// The newest non-yanked version of each of `names` the registry has.
///
/// With `current` (module -> the version a table or an entry holds now), a module stays on its
/// upstream version: the newest `.bcr.N` of `1.3.2` is taken, `1.4.0` is not, unless the module
/// is in `allow_upstream`.  Moving a dependency to another upstream release is a decision
/// someone makes per module; a registry re-cut of the same release is not.  A module without
/// a current version takes the newest of all.
pub fn newest_versions<I, S>(
    registry: &Path,
    names: I,
    current: Option<&IndexMap<String, String>>,
    allow_upstream: &[&str],
) -> Result<IndexMap<String, String>, Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = IndexMap::new();
    for name in names {
        let name = name.as_ref();
        let mut versions = published(registry, name)?;
        let held = current.and_then(|current| current.get(name));
        if let Some(held) = held
            && !allow_upstream.contains(&name)
        {
            let upstream = upstream_version(held);
            versions.retain(|v| upstream_version(v) == upstream);
        }
        if let Some(last) = versions.last() {
            out.insert(name.to_string(), last.clone());
        }
    }
    Ok(out)
}

/// Module -> the newest version the registry has of another upstream release than the one
/// `current` holds: what `newest_versions` left alone, for the message that says so.
pub fn upstream_bumps(registry: &Path, current: &IndexMap<String, String>) -> Result<IndexMap<String, String>, Error> {
    let mut out = IndexMap::new();
    for (name, held) in current {
        let versions = published(registry, name)?;
        if let Some(last) = versions.last()
            && upstream_version(last) != upstream_version(held)
        {
            out.insert(name.clone(), last.clone());
        }
    }
    Ok(out)
}

/// A vendored entry's `source.json`: the archive only (no overlay).
pub fn write_source_json(
    directory: &Path,
    url: &str,
    source_integrity: &str,
    strip_prefix: &str,
) -> Result<PathBuf, Error> {
    let path = directory.join("source.json");
    let mut source = serde_json::Map::new();
    source.insert("integrity".to_string(), Value::from(source_integrity));
    source.insert("strip_prefix".to_string(), Value::from(strip_prefix));
    source.insert("url".to_string(), Value::from(url));
    at(
        fs::write(&path, format!("{}\n", json_dumps(&Value::Object(source), 4))),
        &path,
    )?;
    Ok(path)
}

/// What the consumer's MODULE.bazel needs: the module's dependencies and the archive with
/// the generated BUILD file injected.
pub fn http_archive_snippet(
    name: &str,
    url: &str,
    source_integrity: &str,
    strip_prefix: &str,
    build_file: &str,
    bazel_deps: &[String],
) -> String {
    let deps = bazel_deps.join("\n");
    let head = if deps.is_empty() {
        String::new()
    } else {
        format!("{deps}\n\n")
    };
    head + &format!(
        "http_archive = use_repo_rule(\"@bazel_tools//tools/build_defs/repo:http.bzl\", \"http_archive\")\n\n\
         http_archive(\n    \
             name = \"{name}\",\n    \
             build_file = \"{build_file}\",\n    \
             integrity = \"{source_integrity}\",\n    \
             strip_prefix = \"{strip_prefix}\",\n    \
             urls = [\"{url}\"],\n\
         )\n"
    )
}

/// The homepage an existing `modules/<name>/metadata.json` records, for a regeneration.
pub fn recorded_homepage(registry: &Path, name: &str) -> Result<Option<String>, Error> {
    let Some(metadata) = metadata(registry, name)? else {
        return Ok(None);
    };
    Ok(metadata
        .get("homepage")
        .and_then(Value::as_str)
        .filter(|homepage| !homepage.is_empty())
        .map(str::to_string))
}

/// What `write_entry` runs after the generated files are placed and before the overlay map is
/// taken: it writes the hand-written BUILD files the generated packages lack, returning them.
pub type FinishOverlay<'a> = &'a mut dyn FnMut(&Path) -> Result<Vec<PathBuf>, Error>;

/// Write the module entry; returns (the files written, the stale generated files removed).
///
/// `staging` holds the conversion's files at their paths within the module (`BUILD.bazel`,
/// `lib/BUILD.bazel`, ...); `module_text` is the MODULE.bazel for the overlay and the version
/// directory (never one with a local override).  The files go into `overlay/` under the
/// ownership rules of `ownership::sync`: hand-written files there are kept, and listed in
/// `source.json` with the generated ones.  The archive URL, its integrity and the homepage are
/// inputs, never placeholders: a registry entry with a value to fill in later would need a hand
/// edit after every regeneration.  `finish_overlay(overlay)`, when given, runs after the
/// generated files are placed and before the overlay map is taken: it writes the hand-written
/// BUILD files the generated packages lack, returning them.
#[allow(clippy::too_many_arguments)]
pub fn write_entry(
    registry: &Path,
    name: &str,
    version: &str,
    staging: &Path,
    module_text: &str,
    source_url: &str,
    source_integrity: &str,
    strip_prefix: Option<&str>,
    homepage: &str,
    finish_overlay: Option<FinishOverlay<'_>>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), Error> {
    let module_dir = registry.join("modules").join(name);
    let version_dir = module_dir.join(version);
    let overlay = version_dir.join("overlay");
    at(fs::create_dir_all(&overlay), &overlay)?;
    let staged_module = staging.join("MODULE.bazel");
    at(fs::write(&staged_module, module_text), &staged_module)?;
    let (mut written, removed) = ownership::sync(staging, &overlay, &["MODULE.bazel"])?;
    if let Some(finish_overlay) = finish_overlay {
        written.extend(finish_overlay(&overlay)?);
    }

    let module_path = version_dir.join("MODULE.bazel");
    at(fs::write(&module_path, module_text), &module_path)?;
    written.push(module_path);

    // Keyed and ordered by the posix path, not the Path: Windows paths compare case-insensitively
    // and would order `autoconf.bzl` before `BUILD.bazel`, unlike a run on Linux or macOS.
    let mut overlay_files: Vec<(String, PathBuf)> = Vec::new();
    files_under(&overlay, &mut overlay_files, &overlay);
    overlay_files.retain(|(_, path)| name_of(path) != "MODULE.bazel.lock");
    overlay_files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut overlay_integrity = serde_json::Map::new();
    for (rel, path) in &overlay_files {
        overlay_integrity.insert(rel.clone(), Value::from(integrity(&at(fs::read(path), path)?)));
    }
    // The registry's own keys of an existing source.json (mirror URLs, the patch strip level) and
    // the entry's patches/ directory are kept: they are the registry's, not the conversion's.
    let source_path = version_dir.join("source.json");
    let existing = source_json(&version_dir)?;
    let mut mirror_urls = existing.as_ref().and_then(|existing| existing.mirror_urls.clone());
    if mirror_urls.as_ref().is_none_or(Vec::is_empty)
        && let Some(rest) = source_url.strip_prefix(GNU_FTP)
    {
        // The registry's GNU entries list the project mirrors too: ftp.gnu.org alone times out
        // often enough to fail a CI fetch.
        mirror_urls = Some(GNU_MIRRORS.iter().map(|prefix| format!("{prefix}{rest}")).collect());
    }
    let archive_prefix = match strip_prefix {
        Some(prefix) if !prefix.is_empty() => prefix.to_string(),
        _ => format!("{name}-{}", version.split(".bcr.").next().unwrap_or_default()),
    };
    let mut document = serde_json::Map::new();
    document.insert("url".to_string(), Value::from(source_url));
    if let Some(mirror_urls) = mirror_urls.filter(|urls| !urls.is_empty()) {
        document.insert("mirror_urls".to_string(), Value::from(mirror_urls));
    }
    document.insert("integrity".to_string(), Value::from(source_integrity));
    document.insert("strip_prefix".to_string(), Value::from(archive_prefix));
    document.insert("overlay".to_string(), Value::Object(overlay_integrity));
    let patches_dir = version_dir.join("patches");
    let mut patches = serde_json::Map::new();
    if patches_dir.is_dir() {
        let mut entries: Vec<PathBuf> = at(fs::read_dir(&patches_dir), &patches_dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        entries.sort_by_key(|path| name_of(path));
        for path in entries.iter().filter(|path| path.is_file()) {
            patches.insert(name_of(path), Value::from(integrity(&at(fs::read(path), path)?)));
        }
    }
    if !patches.is_empty() {
        // The registry's default is 0; an entry whose patches carry no a/ b/ prefix has none.
        if let Some(patch_strip) = existing.as_ref().and_then(|existing| existing.patch_strip.clone()) {
            document.insert("patch_strip".to_string(), patch_strip);
        }
        document.insert("patches".to_string(), Value::Object(patches));
    }
    at(
        fs::write(&source_path, format!("{}\n", json_dumps(&Value::Object(document), 4))),
        &source_path,
    )?;
    written.push(source_path);

    // A presubmit a maintainer has edited (more targets, fewer platforms) is theirs to keep.
    let presubmit_path = version_dir.join("presubmit.yml");
    if !presubmit_path.is_file() {
        at(
            fs::write(&presubmit_path, format_name(PRESUBMIT, name)),
            &presubmit_path,
        )?;
        written.push(presubmit_path);
    }

    let metadata_path = module_dir.join("metadata.json");
    let mut metadata = match metadata(registry, name)? {
        Some(metadata) => metadata,
        None => {
            let mut fresh = serde_json::Map::new();
            fresh.insert("homepage".to_string(), Value::from(homepage));
            fresh.insert("maintainers".to_string(), Value::Array(Vec::new()));
            fresh.insert("repository".to_string(), Value::Array(Vec::new()));
            fresh.insert("versions".to_string(), Value::Array(Vec::new()));
            fresh.insert("yanked_versions".to_string(), Value::Object(serde_json::Map::new()));
            fresh
        }
    };
    let versions = metadata
        .entry("versions")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| Error::VersionsNotAList {
            path: metadata_path.clone(),
        })?;
    if !versions.iter().any(|v| v.as_str() == Some(version)) {
        versions.push(Value::from(version));
    }
    at(
        fs::write(&metadata_path, format!("{}\n", json_dumps(&Value::Object(metadata), 4))),
        &metadata_path,
    )?;
    written.push(metadata_path);
    Ok((written, removed))
}

/// `root.rglob("*")`, the files only, each with its posix path relative to `root`: symlinked
/// directories are not entered (Python's `**` does not follow them), symlinked files count as
/// files (`is_file()` follows them).
fn files_under(directory: &Path, out: &mut Vec<(String, PathBuf)>, root: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            out.push((relative_posix(&path, root), path));
        } else if path.is_dir() && !fs::symlink_metadata(&path).map(|m| m.is_symlink()).unwrap_or(false) {
            files_under(&path, out, root);
        }
    }
}

/// `path.relative_to(root).as_posix()`.
fn relative_posix(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// `template.format(name=name)` for a template whose only field is `{name}`: `{{` and `}}`
/// render as one brace.
fn format_name(template: &str, name: &str) -> String {
    let mut out = String::with_capacity(template.len() + name.len());
    let mut rest = template;
    while let Some(index) = rest.find(['{', '}']) {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        if let Some(after) = rest.strip_prefix("{{") {
            out.push('{');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("}}") {
            out.push('}');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{name}") {
            out.push_str(name);
            rest = after;
        } else {
            out.push_str(&rest[..1]);
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Python's `json.dumps(value, indent=indent)`: `ensure_ascii` strings, `", "` item separators
/// becoming a comma and a newline, `": "` between a key and its value, empty containers as
/// `{}` and `[]`.
fn json_dumps(value: &Value, indent: usize) -> String {
    let mut out = String::new();
    dump_value(value, indent, 0, &mut out);
    out
}

fn dump_value(value: &Value, indent: usize, level: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&dump_number(number)),
        Value::String(text) => out.push_str(&json_string(text)),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent * (level + 1)));
                dump_value(item, indent, level + 1, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(indent * level));
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent * (level + 1)));
                out.push_str(&json_string(key));
                out.push_str(": ");
                dump_value(item, indent, level + 1, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(indent * level));
            out.push('}');
        }
    }
}

/// A JSON number as Python writes it: an int as is, a float by `float.__repr__`.
fn dump_number(number: &serde_json::Number) -> String {
    if let Some(item) = number.as_i64() {
        return item.to_string();
    }
    if let Some(item) = number.as_u64() {
        return item.to_string();
    }
    number.as_f64().map(float_repr).unwrap_or_else(|| number.to_string())
}

/// Python's `repr(float)`: the shortest round-tripping digits, fixed notation while the decimal
/// point sits within `-4 <= exponent < 16`, scientific (`1e+16`, `1.5e-05`) otherwise.
fn float_repr(item: f64) -> String {
    if item.is_nan() {
        return "NaN".to_string();
    }
    if item.is_infinite() {
        return if item > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if item == 0.0 {
        return if item.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let sci = format!("{:e}", item.abs());
    let (mantissa, exponent) = sci.split_once('e').expect("Rust's {:e} always writes an exponent");
    let exponent: i32 = exponent.parse().expect("Rust's {:e} writes a decimal exponent");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let sign = if item < 0.0 { "-" } else { "" };
    let decpt = exponent + 1;
    if !(-3..=16).contains(&decpt) {
        let (first, rest) = digits.split_at(1);
        let fraction = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let exp_sign = if exponent < 0 { "-" } else { "+" };
        return format!("{sign}{first}{fraction}e{exp_sign}{:02}", exponent.abs());
    }
    let body = if decpt <= 0 {
        format!("0.{}{}", "0".repeat((-decpt) as usize), digits)
    } else if decpt as usize >= digits.len() {
        format!("{}{}.0", digits, "0".repeat(decpt as usize - digits.len()))
    } else {
        let (whole, fraction) = digits.split_at(decpt as usize);
        format!("{whole}.{fraction}")
    };
    format!("{sign}{body}")
}

/// Python's JSON string encoding with `ensure_ascii=True`: everything outside ` `..`~` is a
/// `\uXXXX` escape (a surrogate pair beyond the BMP), the usual short escapes first.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mark inside a leading docstring, the form of a generated file with one.
    const OURS_DOCSTRING: &str =
        "\"\"\"x: generated by rules_cc_autoconf convert.\n\n@generated from configure.ac\"\"\"\n";

    /// Write `text` to `path`, creating its directories.
    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn loads(path: &Path) -> Value {
        serde_json::from_str(&read(path)).unwrap()
    }

    fn keys(value: &Value) -> Vec<String> {
        value.as_object().unwrap().keys().cloned().collect()
    }

    fn pins(items: &[(&str, &str)]) -> IndexMap<String, String> {
        items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn test_entry_from_path() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path();
        let directory = tmp_path.join("registry/modules/foo/1.2.bcr.1");
        fs::create_dir_all(&directory).unwrap();
        let first = entry(&directory).unwrap();
        assert_eq!(
            (first.name.as_str(), first.version.as_deref()),
            ("foo", Some("1.2.bcr.1"))
        );
        assert_eq!(first.registry, Some(resolve(tmp_path).join("registry")));
        assert_eq!(first.source, None);
        assert_eq!(first.decisions(), resolve(&directory).join("decisions.bzl"));
        // A regeneration: source.json is there.
        fs::write(
            directory.join("source.json"),
            serde_json::json!({"url": "https://x/foo-1.2.tar.gz", "integrity": "sha256-abc", "strip_prefix": "foo-1.2"})
                .to_string(),
        )
        .unwrap();
        let regenerated = entry(&directory).unwrap().source;
        assert!(regenerated.is_some());
        assert_eq!(regenerated.unwrap().url.as_deref(), Some("https://x/foo-1.2.tar.gz"));
        assert!(matches!(
            entry(&tmp_path.join("registry/foo")),
            Err(Error::NotRegistryEntry { .. })
        ));
        // A registry entry is not a vendored one.
        assert!(matches!(vendored_entry(&directory), Err(Error::RegistryEntry { .. })));
    }

    #[test]
    fn test_vendored_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let directory = tmp.path().join("3rdparty/foo");
        fs::create_dir_all(&directory).unwrap();
        let vendored = vendored_entry(&directory).unwrap();
        assert_eq!(
            (
                vendored.name.as_str(),
                vendored.version.clone(),
                vendored.registry.clone(),
                vendored.source.clone()
            ),
            ("foo", None, None, None)
        );
        write_source_json(&directory, "https://x/foo-1.2.tar.gz", "sha256-abc", "foo-1.2").unwrap();
        assert_eq!(
            vendored_entry(&directory).unwrap().source,
            Some(SourceJson {
                integrity: Some("sha256-abc".to_string()),
                strip_prefix: Some("foo-1.2".to_string()),
                url: Some("https://x/foo-1.2.tar.gz".to_string()),
                ..Default::default()
            })
        );
        assert_eq!(
            read(&directory.join("source.json")),
            "{\n    \"integrity\": \"sha256-abc\",\n    \"strip_prefix\": \"foo-1.2\",\n    \"url\": \"https://x/foo-1.2.tar.gz\"\n}\n"
        );
        let snippet = http_archive_snippet(
            "foo",
            "https://x/foo-1.2.tar.gz",
            "sha256-abc",
            "foo-1.2",
            "//3rdparty/foo:BUILD.foo.bazel",
            &["bazel_dep(name = \"zlib\", version = \"1.3.2\")".to_string()],
        );
        assert!(
            snippet.starts_with("bazel_dep(name = \"zlib\", version = \"1.3.2\")\n\nhttp_archive = use_repo_rule(")
        );
        assert!(snippet.contains("    build_file = \"//3rdparty/foo:BUILD.foo.bazel\",\n"));
        assert!(snippet.contains("    urls = [\"https://x/foo-1.2.tar.gz\"],\n"));
    }

    /// The overlay owns its files: generated ones are replaced, hand-written ones kept and listed
    /// in source.json with the generated, the converter's stale ones removed; presubmit.yml is the
    /// maintainer's once edited; a hand-written file where the conversion writes stops the run.
    #[test]
    fn test_write_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path();
        let (registry, staging) = (tmp_path.join("registry"), tmp_path.join("staging"));
        write(&staging.join("BUILD.bazel"), &format!("{OURS_DOCSTRING}# b\n"));
        write(&staging.join("lib/BUILD.bazel"), &format!("{OURS_DOCSTRING}# l\n"));

        let write_entry = |staging: &Path| {
            super::write_entry(
                &registry,
                "foo",
                "1.2.bcr.1",
                staging,
                &format!("{OURS_DOCSTRING}# m\n"),
                "https://x/foo-1.2.tar.gz",
                "sha256-abc",
                None,
                "https://x",
                None,
            )
        };

        let (written, removed) = write_entry(&staging).unwrap();
        let version_dir = registry.join("modules/foo/1.2.bcr.1");
        let overlay = version_dir.join("overlay");
        assert!(written.contains(&version_dir.join("presubmit.yml")));
        assert!(removed.is_empty());
        let source_json = loads(&version_dir.join("source.json"));
        assert_eq!(source_json["strip_prefix"], "foo-1.2");
        let mut overlay_keys = keys(&source_json["overlay"]);
        overlay_keys.sort();
        assert_eq!(overlay_keys, ["BUILD.bazel", "MODULE.bazel", "lib/BUILD.bazel"]);
        assert_eq!(
            read(&version_dir.join("MODULE.bazel")),
            format!("{OURS_DOCSTRING}# m\n")
        );
        assert_eq!(
            read(&version_dir.join("presubmit.yml")),
            PRESUBMIT.replace("{{", "{").replace("}}", "}").replace("{name}", "foo")
        );
        assert!(read(&version_dir.join("presubmit.yml")).contains("    platform: ${ platform }\n"));
        assert_eq!(
            read(&registry.join("modules/foo/metadata.json")),
            "{\n    \"homepage\": \"https://x\",\n    \"maintainers\": [],\n    \"repository\": [],\n    \"versions\": [\n        \"1.2.bcr.1\"\n    ],\n    \"yanked_versions\": {}\n}\n"
        );

        // Hand-written files join the overlay; a regeneration without lib/ keeps them, lists
        // them, drops the generated lib/BUILD.bazel and leaves the edited presubmit alone.
        write(&overlay.join("tests/BUILD.bazel"), "cc_test(name = \"t\")\n");
        write(&overlay.join("geninit.bzl"), "def geninit():\n    pass\n");
        write(&overlay.join("MODULE.bazel.lock"), "{}\n");
        fs::write(version_dir.join("presubmit.yml"), "edited\n").unwrap();
        let staging2 = tmp_path.join("staging2");
        write(&staging2.join("BUILD.bazel"), &format!("{OURS_DOCSTRING}# b2\n"));
        let (_written, removed) = write_entry(&staging2).unwrap();
        assert_eq!(read(&version_dir.join("presubmit.yml")), "edited\n");
        assert_eq!(read(&overlay.join("BUILD.bazel")), format!("{OURS_DOCSTRING}# b2\n"));
        assert_eq!(
            removed
                .iter()
                .map(|p| relative_posix(p, &version_dir))
                .collect::<Vec<_>>(),
            ["overlay/lib/BUILD.bazel"]
        );
        assert!(!overlay.join("lib").exists());
        let source_json = loads(&version_dir.join("source.json"));
        // In the order of the posix paths' bytes on every host (not Windows' case-insensitive Path order).
        assert_eq!(
            keys(&source_json["overlay"]),
            ["BUILD.bazel", "MODULE.bazel", "geninit.bzl", "tests/BUILD.bazel"]
        );
        assert_eq!(
            source_json["overlay"]["geninit.bzl"],
            integrity(b"def geninit():\n    pass\n")
        );
        let metadata = loads(&registry.join("modules/foo/metadata.json"));
        assert_eq!(metadata["versions"], serde_json::json!(["1.2.bcr.1"]));

        // A hand-written BUILD.bazel where the conversion writes one: refused, nothing written.
        fs::write(overlay.join("BUILD.bazel"), "# mine\n").unwrap();
        let staging3 = tmp_path.join("staging3");
        write(&staging3.join("BUILD.bazel"), &format!("{OURS_DOCSTRING}# b3\n"));
        assert!(matches!(
            write_entry(&staging3),
            Err(Error::Ownership(ownership::Error::Conflict(_)))
        ));
        assert_eq!(read(&overlay.join("BUILD.bazel")), "# mine\n");
    }

    /// A GNU archive gets the project mirrors; an existing source.json's own keys and the
    /// entry's patches are kept, in the registry's key order.
    #[test]
    fn test_write_entry_keeps_the_registry_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path();
        let (registry, staging) = (tmp_path.join("registry"), tmp_path.join("staging"));
        write(&staging.join("BUILD.bazel"), &format!("{OURS_DOCSTRING}# b\n"));
        let version_dir = registry.join("modules/foo/1.2.bcr.1");
        write(&version_dir.join("patches/0001-a.patch"), "--- a\n+++ b\n");
        write(
            &version_dir.join("source.json"),
            "{\"url\": \"u\", \"integrity\": \"i\", \"strip_prefix\": \"s\", \"patch_strip\": 1}",
        );
        write(
            &registry.join("modules/foo/metadata.json"),
            "{\"homepage\": \"https://y\", \"maintainers\": [{\"name\": \"m\", \"do_not_notify\": true}], \"versions\": [\"1.2\"], \"yanked_versions\": {}, \"deps_dev_id\": 7}",
        );
        write_entry(
            &registry,
            "foo",
            "1.2.bcr.1",
            &staging,
            "# m\n",
            "https://ftp.gnu.org/gnu/foo/foo-1.2.tar.gz",
            "sha256-abc",
            Some(""),
            "https://x",
            None,
        )
        .unwrap();
        assert_eq!(
            read(&version_dir.join("source.json")),
            format!(
                "{{\n    \"url\": \"https://ftp.gnu.org/gnu/foo/foo-1.2.tar.gz\",\n    \"mirror_urls\": [\n        \"https://ftpmirror.gnu.org/gnu/foo/foo-1.2.tar.gz\",\n        \"https://mirrors.kernel.org/gnu/foo/foo-1.2.tar.gz\"\n    ],\n    \"integrity\": \"sha256-abc\",\n    \"strip_prefix\": \"foo-1.2\",\n    \"overlay\": {{\n        \"BUILD.bazel\": \"{}\",\n        \"MODULE.bazel\": \"{}\"\n    }},\n    \"patch_strip\": 1,\n    \"patches\": {{\n        \"0001-a.patch\": \"{}\"\n    }}\n}}\n",
                integrity(format!("{OURS_DOCSTRING}# b\n").as_bytes()),
                integrity(b"# m\n"),
                integrity(b"--- a\n+++ b\n"),
            )
        );
        assert_eq!(
            read(&registry.join("modules/foo/metadata.json")),
            "{\n    \"homepage\": \"https://y\",\n    \"maintainers\": [\n        {\n            \"name\": \"m\",\n            \"do_not_notify\": true\n        }\n    ],\n    \"versions\": [\n        \"1.2\",\n        \"1.2.bcr.1\"\n    ],\n    \"yanked_versions\": {},\n    \"deps_dev_id\": 7\n}\n"
        );
        assert_eq!(
            recorded_homepage(&registry, "foo").unwrap().as_deref(),
            Some("https://y")
        );
        assert_eq!(recorded_homepage(&registry, "bar").unwrap(), None);
    }

    /// A dependency takes the newest `.bcr.N` of the upstream release it already depends on; a
    /// newer upstream release is reported, and taken only for a module named in `allow_upstream`
    /// or one without a current version.  Yanked versions never count.
    #[test]
    fn test_newest_versions_stay_on_the_upstream_release() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = tmp.path().join("registry");
        fs::create_dir_all(registry.join("modules/zlib")).unwrap();
        fs::write(
            registry.join("modules/zlib/metadata.json"),
            serde_json::json!({
                "versions": ["1.3.1.bcr.1", "1.3.1.bcr.2", "1.3.1.bcr.3", "1.4.0", "1.4.0.bcr.1"],
                "yanked_versions": {"1.3.1.bcr.3": "broken"},
            })
            .to_string(),
        )
        .unwrap();
        let held = pins(&[("zlib", "1.3.1.bcr.1")]);
        assert_eq!(
            newest_versions(&registry, ["zlib"], Some(&held), &[]).unwrap(),
            pins(&[("zlib", "1.3.1.bcr.2")])
        );
        assert_eq!(
            newest_versions(&registry, ["zlib"], Some(&held), &["zlib"]).unwrap(),
            pins(&[("zlib", "1.4.0.bcr.1")])
        );
        assert_eq!(
            newest_versions(&registry, ["zlib"], None, &[]).unwrap(),
            pins(&[("zlib", "1.4.0.bcr.1")])
        );
        assert_eq!(
            newest_versions(&registry, ["zlib", "nothere"], Some(&pins(&[("zlib", "1.4.0")])), &[]).unwrap(),
            pins(&[("zlib", "1.4.0.bcr.1")])
        );
        assert_eq!(
            upstream_bumps(&registry, &held).unwrap(),
            pins(&[("zlib", "1.4.0.bcr.1")])
        );
        assert_eq!(
            upstream_bumps(&registry, &pins(&[("zlib", "1.4.0")])).unwrap(),
            pins(&[])
        );
    }

    /// A library the entry's MODULE.bazel pins keeps its upstream release on regeneration; a fresh
    /// `.bcr.N` without a MODULE.bazel yet reads its predecessor's, the newest published version
    /// other than its own; a module's first version pins nothing.
    #[test]
    fn test_entry_pins_come_from_the_entry_or_its_predecessor() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = tmp.path().join("registry");
        for (version, openssl) in [("2.5.2", "3.5.5.bcr.2"), ("2.5.2.bcr.1", "3.5.5.bcr.4")] {
            fs::create_dir_all(registry.join("modules/ppp").join(version)).unwrap();
            fs::write(
                registry.join("modules/ppp").join(version).join("MODULE.bazel"),
                format!(
                    "module(name = \"ppp\", version = \"{version}\")\nbazel_dep(name = \"openssl\", version = \"{openssl}\")\n"
                ),
            )
            .unwrap();
        }
        fs::create_dir(registry.join("modules/ppp/2.5.2.bcr.2")).unwrap();
        fs::write(
            registry.join("modules/ppp/metadata.json"),
            serde_json::json!({"versions": ["2.5.2", "2.5.2.bcr.1", "2.5.2.bcr.2"], "yanked_versions": {}}).to_string(),
        )
        .unwrap();
        fs::create_dir(registry.join("modules/openssl")).unwrap();
        fs::write(
            registry.join("modules/openssl/metadata.json"),
            serde_json::json!({"versions": ["3.5.5.bcr.4", "3.5.5.bcr.5", "4.0.1.bcr.0"], "yanked_versions": {}})
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            entry_pins(&entry(&registry.join("modules/ppp/2.5.2.bcr.1")).unwrap()).unwrap(),
            pins(&[("openssl", "3.5.5.bcr.4")])
        );
        let fresh = entry(&registry.join("modules/ppp/2.5.2.bcr.2")).unwrap();
        assert_eq!(entry_pins(&fresh).unwrap(), pins(&[("openssl", "3.5.5.bcr.4")]));
        // What the regeneration then takes: the newest .bcr.N of the pinned release, not the table's 4.0.1.
        let table = pins(&[("openssl", "4.0.1.bcr.0")]);
        let fresh_pins = entry_pins(&fresh).unwrap();
        let current: IndexMap<String, String> = table
            .iter()
            .map(|(name, version)| (name.clone(), fresh_pins.get(name).unwrap_or(version).clone()))
            .collect();
        assert_eq!(
            newest_versions(&registry, table.keys(), Some(&current), &[]).unwrap(),
            pins(&[("openssl", "3.5.5.bcr.5")])
        );
        assert_eq!(
            upstream_bumps(&registry, &current).unwrap(),
            pins(&[("openssl", "4.0.1.bcr.0")])
        );
        fs::create_dir_all(registry.join("modules/new/1.0")).unwrap();
        fs::write(
            registry.join("modules/new/metadata.json"),
            serde_json::json!({"versions": ["1.0"], "yanked_versions": {}}).to_string(),
        )
        .unwrap();
        assert_eq!(
            entry_pins(&entry(&registry.join("modules/new/1.0")).unwrap()).unwrap(),
            pins(&[])
        );
    }

    #[test]
    fn test_json_dumps_as_python() {
        let value = serde_json::json!({"a": [1, {"b": "\u{e9}\n"}, []], "c": {}, "d": 1.5, "e": null, "f": false});
        assert_eq!(
            json_dumps(&value, 4),
            "{\n    \"a\": [\n        1,\n        {\n            \"b\": \"\\u00e9\\n\"\n        },\n        []\n    ],\n    \"c\": {},\n    \"d\": 1.5,\n    \"e\": null,\n    \"f\": false\n}"
        );
        assert_eq!(float_repr(1e16), "1e+16");
        assert_eq!(float_repr(0.0001), "0.0001");
        assert_eq!(float_repr(0.00001), "1e-05");
        assert_eq!(format_name("a{{b}}{name}{x}", "n"), "a{b}n{x}");
    }
}
