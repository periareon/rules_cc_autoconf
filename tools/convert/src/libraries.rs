//! C libraries a configure script probes for (`AC_CHECK_LIB`, `AC_SEARCH_LIBS`, `-l` in its
//! own shell, a probe including the library's header) or a Makefile.am links (`-lgmp`) that the
//! Bazel Central Registry provides as modules.
//!
//! A converted project cannot link what the host happens to have: a probe against the sandbox's
//! toolchain alone would differ from machine to machine.  Where the library is a registry
//! module, the converter gives the probe the library instead: the module is a `bazel_dep` of the
//! generated MODULE.bazel, its target a `cc_deps` entry of the root autoconf targets (so every
//! check compiles against its headers and links its archive, as configure does with the library
//! installed) and a `dep` of what links it.  `AC_CHECK_LIB`, `AC_SEARCH_LIBS` and the header
//! probes stay real checks.  The report says so; a `link:` decision still overrides a Makefile
//! item.
//!
//! The table is `libraries.toml` next to this module, generated from a registry clone by
//! `bazel run //tools/convert:update_libraries` (see `update_libraries.py` for the `-l` names it
//! knows and how each is verified).  Library names are the `-l` names.

use std::cmp::Ordering;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};

/// Where the table sits in runfiles.
pub const SNAPSHOT_RLOCATION: &str = "_main/tools/convert/libraries.toml";

/// A registry module standing for a `-l` library.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Library {
    /// The registry module.
    pub module: String,
    /// The module version the table was generated against.
    pub version: String,
    /// The module's library target, as a dependency label (`@gmp//:gmp`).
    pub label: String,
    /// The headers that identify the library (`gmp.h`), from the table's `[headers]`: a probe
    /// including one compiles and links against it (see `update_libraries.HEADERS`).
    pub headers: Vec<String>,
}

/// Why the table could not be read.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// `libraries.toml` is neither in runfiles nor beside the sources.
    #[error("Cannot locate {SNAPSHOT_RLOCATION}")]
    NotFound,
    /// The table could not be read.
    #[error("{}: {source}", path.display())]
    Io {
        /// The table's path.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// The table is not the TOML `table()` expects.
    #[error("{}: {message}", path.display())]
    Toml {
        /// The table's path.
        path: PathBuf,
        /// What was wrong with it.
        message: String,
    },
}

/// `libraries.toml` through the runfiles Bazel hands a binary or test (`autotools::rlocation`
/// reads the manifest, the directory or `<argv0>.runfiles`); the converter only ever runs
/// under Bazel.
fn snapshot_path() -> Result<PathBuf, Error> {
    match autotools::rlocation(SNAPSHOT_RLOCATION) {
        Some(found) if found.exists() => Ok(found),
        _ => Err(Error::NotFound),
    }
}

/// Module -> version overriding the table's (`pin_versions`): entry mode pins the modules the
/// registry checkout holds to its newest version, so a set cut together depends on itself.
static PINS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// What `table()` computed, until `pin_versions` clears it (the `lru_cache`).
static TABLE: Mutex<Option<Arc<IndexMap<String, Library>>>> = Mutex::new(None);
/// What `headers()` computed, until `pin_versions` clears it.
static HEADERS: Mutex<Option<Arc<IndexMap<String, String>>>> = Mutex::new(None);
/// What `by_module()` computed, until `pin_versions` clears it.
static BY_MODULE: Mutex<Option<Arc<IndexMap<String, Library>>>> = Mutex::new(None);

/// A cache's guard, poisoning ignored (the caches hold plain data).
fn lock<T>(cache: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Override the table's version for each module of `versions`.
pub fn pin_versions(versions: &IndexMap<String, String>) {
    {
        let mut pins = lock(&PINS);
        for (module, version) in versions {
            match pins.iter_mut().find(|(m, _)| m == module) {
                Some(pin) => pin.1 = version.clone(),
                None => pins.push((module.clone(), version.clone())),
            }
        }
    }
    *lock(&TABLE) = None;
    *lock(&BY_MODULE) = None;
    *lock(&HEADERS) = None;
}

/// A TOML table read into an insertion-ordered map (`tomllib` keeps file order).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ordered<V>(IndexMap<String, V>);

impl<'de, V: Deserialize<'de>> Deserialize<'de> for Ordered<V> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedVisitor<V>(std::marker::PhantomData<V>);
        impl<'de, V: Deserialize<'de>> Visitor<'de> for OrderedVisitor<V> {
            type Value = Ordered<V>;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a table")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut map = IndexMap::with_capacity(access.size_hint().unwrap_or(0));
                while let Some((key, value)) = access.next_entry::<String, V>()? {
                    map.insert(key, value);
                }
                Ok(Ordered(map))
            }
        }
        deserializer.deserialize_map(OrderedVisitor(std::marker::PhantomData))
    }
}

/// One `[libraries.<name>]` entry of the table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Entry {
    /// The registry module.
    module: String,
    /// The module version the table was generated against.
    version: String,
    /// The module's library target.
    label: String,
}

/// The table file: `[libraries.<name>]` entries and the `[headers]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Snapshot {
    /// `-l` name -> entry.
    libraries: Ordered<Entry>,
    /// Header -> the `-l` name it identifies.
    #[serde(default = "empty_headers")]
    headers: Ordered<String>,
}

/// `data.get("headers", {})`.
fn empty_headers() -> Ordered<String> {
    Ordered(IndexMap::new())
}

/// `table()`, or why libraries.toml could not be read.
pub fn try_table() -> Result<Arc<IndexMap<String, Library>>, Error> {
    if let Some(cached) = lock(&TABLE).as_ref() {
        return Ok(Arc::clone(cached));
    }
    let path = snapshot_path()?;
    let text = std::fs::read_to_string(&path).map_err(|source| Error::Io {
        path: path.clone(),
        source,
    })?;
    let data: Snapshot = toml::from_str(&text).map_err(|error| Error::Toml {
        path: path.clone(),
        message: error.to_string(),
    })?;
    let mut headers_of: IndexMap<String, Vec<String>> = IndexMap::new();
    for (header, name) in &data.headers.0 {
        headers_of.entry(name.clone()).or_default().push(header.clone());
    }
    let pins = lock(&PINS).clone();
    let table: IndexMap<String, Library> = data
        .libraries
        .0
        .iter()
        .map(|(name, entry)| {
            let mut headers = headers_of.get(name).cloned().unwrap_or_default();
            headers.sort();
            let version = pins
                .iter()
                .find(|(module, _)| *module == entry.module)
                .map_or(entry.version.clone(), |(_, version)| version.clone());
            (
                name.clone(),
                Library {
                    module: entry.module.clone(),
                    version,
                    label: entry.label.clone(),
                    headers,
                },
            )
        })
        .collect();
    let table = Arc::new(table);
    *lock(&TABLE) = Some(Arc::clone(&table));
    Ok(table)
}

/// `-l` name -> registry library, from libraries.toml (versions as pinned), each with the
/// headers of the `[headers]` table that name it.
pub fn table() -> Arc<IndexMap<String, Library>> {
    // The table ships with the tool: not finding or not parsing it is a broken installation.
    try_table().unwrap_or_else(|error| panic!("{error}"))
}

/// Header -> the `-l` name of the library it identifies (`gmp.h` -> gmp): a probe's
/// `#include` of one links that library, as `-lgmp` in configure's own shell would.
pub fn headers() -> Arc<IndexMap<String, String>> {
    if let Some(cached) = lock(&HEADERS).as_ref() {
        return Arc::clone(cached);
    }
    let mut out = IndexMap::new();
    for (name, entry) in table().iter() {
        for header in &entry.headers {
            out.insert(header.clone(), name.clone());
        }
    }
    let out = Arc::new(out);
    *lock(&HEADERS) = Some(Arc::clone(&out));
    out
}

/// The `-l` name of the registry library that ships `header`: one of its identifying headers,
/// or a header of the same directory as one (`openssl/opensslv.h` beside `openssl/ssl.h`).
pub fn library_of_header(header: &str) -> Option<String> {
    let headers = headers();
    if let Some(name) = headers.get(header) {
        return Some(name.clone());
    }
    let (directory, _) = header.rsplit_once('/')?;
    headers
        .iter()
        .find(|(known, _)| known.rsplit_once('/').is_some_and(|(dir, _)| dir == directory))
        .map(|(_, name)| name.clone())
}

/// The identifying headers of the registry library a dependency label names (`@gmp//:gmp`
/// -> {gmp.h}); empty for a label the table does not list.
pub fn headers_of_label(label: &str) -> IndexSet<String> {
    table()
        .values()
        .filter(|entry| entry.label == label)
        .flat_map(|entry| entry.headers.iter().cloned())
        .collect()
}

/// Module name -> its library, for modules that back exactly one `-l` name or whose name is
/// one of them (`zlib` -> z; `openssl` backs ssl and crypto and is not resolved).
fn by_module() -> Arc<IndexMap<String, Library>> {
    if let Some(cached) = lock(&BY_MODULE).as_ref() {
        return Arc::clone(cached);
    }
    let mut groups: IndexMap<String, IndexMap<String, Library>> = IndexMap::new();
    for (lib, entry) in table().iter() {
        groups
            .entry(entry.module.clone())
            .or_default()
            .insert(lib.clone(), entry.clone());
    }
    let mut out = IndexMap::new();
    for (module, libs) in &groups {
        let short = module.strip_prefix("lib").unwrap_or(module);
        if libs.len() == 1 {
            if let Some(only) = libs.values().next() {
                out.insert(module.clone(), only.clone());
            }
        } else if let Some(found) = libs.get(module) {
            out.insert(module.clone(), found.clone());
        } else if let Some(found) = libs.get(short) {
            out.insert(module.clone(), found.clone());
        }
    }
    let out = Arc::new(out);
    *lock(&BY_MODULE) = Some(Arc::clone(&out));
    out
}

/// One package of a PKG_CHECK_MODULES list: name, operator and version.
static SPEC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([A-Za-z0-9_.+-]+)\s*(?:(>=|<=|!=|=|>|<)\s*(\$?[A-Za-z0-9._~${}+-]*))?")
        .expect("the spec pattern is valid")
});

/// pkg-config names that the `-l` names and module names of the table do not spell: the
/// `-l` names they stand for (`openssl` is both of OpenSSL's libraries).
pub static PKG_CONFIG_ALIASES: LazyLock<IndexMap<&'static str, Vec<&'static str>>> = LazyLock::new(|| {
    IndexMap::from([
        ("alsa", vec!["asound"]),
        ("libusb-1.0", vec!["usb-1.0"]),
        ("openssl", vec!["ssl", "crypto"]),
        ("libxml-2.0", vec!["xml2"]),
        ("libsystemd", vec!["systemd"]),
        ("libudev", vec!["udev"]),
        ("mount", vec!["mount"]),
        ("blkid", vec!["blkid"]),
        ("uuid", vec!["uuid"]),
        ("libpcre2-8", vec!["pcre2-8"]),
        ("libpcre", vec!["pcre"]),
        ("libzmq", vec!["zmq"]),
        ("libcrypto", vec!["crypto"]),
        ("libssl", vec!["ssl"]),
    ])
});

/// The packages of a PKG_CHECK_MODULES list (`fuse3 >= 3.1 glib-2.0`): (name, operator,
/// version), the latter two None without a constraint; a version spelled by a shell variable
/// (`ogg >= $REQ`) is kept as written, for the caller to treat as unchecked.
pub fn parse_specs(text: &str) -> Vec<(String, Option<String>, Option<String>)> {
    SPEC_RE
        .captures_iter(text)
        .filter(|m| m.get(1).is_some_and(|name| !name.as_str().is_empty()))
        .map(|m| {
            (
                m[1].to_string(),
                m.get(2).map(|op| op.as_str().to_string()),
                m.get(3)
                    .map(|v| v.as_str())
                    .filter(|v| !v.is_empty())
                    .map(str::to_string),
            )
        })
        .collect()
}

/// The registry libraries a pkg-config package name stands for (usually one), or None.
pub fn known_pkg(name: &str) -> Option<Vec<Library>> {
    if let Some(libs) = PKG_CONFIG_ALIASES.get(name) {
        let table = table();
        let found: Vec<Library> = libs.iter().filter_map(|lib| table.get(*lib).cloned()).collect();
        return if found.is_empty() { None } else { Some(found) };
    }
    known(name).map(|library| vec![library])
}

/// The upstream version in a registry version: `1.3.2.bcr.2` -> `1.3.2`.
pub fn upstream_version(version: &str) -> String {
    version
        .split_once(".bcr.")
        .map_or(version, |(upstream, _)| upstream)
        .to_string()
}

/// One part of a version key: numbers before letters, numbers by value (Python's
/// `(0, int)` and `(1, str)` tuples).
#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionPart {
    /// A run of digits, leading zeros dropped (empty for zero), compared by value.
    Number(String),
    /// A run of letters.
    Letters(String),
}

impl Ord for VersionPart {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (VersionPart::Number(a), VersionPart::Number(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (VersionPart::Number(_), VersionPart::Letters(_)) => Ordering::Less,
            (VersionPart::Letters(_), VersionPart::Number(_)) => Ordering::Greater,
            (VersionPart::Letters(a), VersionPart::Letters(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for VersionPart {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The segment separators of a version.
static VERSION_SEP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.\-_+~]").expect("the separator pattern is valid"));
/// The numeric and alphabetic runs of a version segment.
static VERSION_PART_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[0-9]+|[A-Za-z]+").expect("the part pattern is valid"));

/// pkg-config's ordering: dotted segments compared numerically, letters after numbers.
fn version_key(version: &str) -> Vec<VersionPart> {
    // NOTE(port): the Python's `\d+` also takes non-ASCII digits, which `int()` converts; a
    // version is ASCII, so the ASCII class is used here.
    let mut key = Vec::new();
    for segment in VERSION_SEP_RE.split(version) {
        for part in VERSION_PART_RE.find_iter(segment) {
            let part = part.as_str();
            if part.as_bytes()[0].is_ascii_digit() {
                key.push(VersionPart::Number(part.trim_start_matches('0').to_string()));
            } else {
                key.push(VersionPart::Letters(part.to_string()));
            }
        }
    }
    key
}

/// `have operator want` in pkg-config's version order; True without a constraint.
pub fn version_satisfies(have: &str, operator: Option<&str>, want: Option<&str>) -> bool {
    let (Some(operator), Some(want)) = (operator.filter(|op| !op.is_empty()), want.filter(|w| !w.is_empty())) else {
        return true;
    };
    let (mut a, mut b) = (version_key(have), version_key(want));
    // Missing trailing segments count as zero (1.3 == 1.3.0).
    while a.len() < b.len() {
        a.push(VersionPart::Number(String::new()));
    }
    while b.len() < a.len() {
        b.push(VersionPart::Number(String::new()));
    }
    match operator {
        ">=" => a >= b,
        "<=" => a <= b,
        "=" => a == b,
        "!=" => a != b,
        ">" => a > b,
        "<" => a < b,
        // The operators come from `parse_specs`' pattern (Python: a KeyError).
        other => panic!("KeyError: {other:?}"),
    }
}

/// `-l` names a platform's own C library or SDK provides: link options, never registry modules.
/// Without the list a trailing-digit lookup would take Windows' crypt32 for libxcrypt.
pub static SYSTEM_LIBRARIES: LazyLock<IndexSet<&'static str>> = LazyLock::new(|| {
    let mut all = IndexSet::from([
        // POSIX / libc
        "c", "m", "dl", "rt", "pthread", "resolv", "socket", "nsl", "util", "crypt", "iconv", "intl", "execinfo", "kvm",
        // Windows
        "advapi32", "bcrypt", "crypt32", "dnsapi", "gdi32", "iphlpapi", "kernel32", "mswsock", "netapi32", "ntdll",
        "ole32", "oleaut32", "psapi", "secur32", "shell32", "shlwapi", "user32", "userenv", "uuid", "winmm", "ws2_32",
        "wsock32",
    ]);
    // These three the registry does provide (libxcrypt, libiconv, gettext).
    for provided in ["crypt", "iconv", "intl"] {
        all.shift_remove(provided);
    }
    all
});

/// The registry library for a library name, if any: the `-l` name (`gmp`, `-lgmp`), the
/// `lib`-prefixed spelling (`libz`), the module or pkg-config name (`zlib`, `libcurl`), or one
/// with a trailing version (`libpng16`).  A platform's own library (`SYSTEM_LIBRARIES`) is
/// none of these, whatever a stripped spelling would match.
pub fn known(name: &str) -> Option<Library> {
    let name = name.strip_prefix("-l").unwrap_or(name);
    if SYSTEM_LIBRARIES.contains(name) {
        return None;
    }
    let mut candidates = vec![name.to_string()];
    if let Some(rest) = name.strip_prefix("lib") {
        candidates.push(rest.to_string());
    }
    let stripped: Vec<String> = candidates
        .iter()
        .map(|c| {
            c.trim_end_matches(|ch: char| ch.is_ascii_digit() || ch == '.')
                .to_string()
        })
        .zip(candidates.iter())
        .filter(|(stripped, c)| stripped != *c)
        .map(|(stripped, _)| stripped)
        .collect();
    candidates.extend(stripped);
    let (table, by_module) = (table(), by_module());
    for candidate in &candidates {
        if let Some(found) = table.get(candidate).or_else(|| by_module.get(candidate)) {
            return Some(found.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `value`, which the test expects a lookup to have found: fails on None (`helpers.must`).
    fn must<T>(value: Option<T>) -> T {
        value.expect("the lookup finds it")
    }

    /// The table's entry for `name`, which the test expects to be there.
    fn known_entry(name: &str) -> Library {
        must(known(name))
    }

    #[test]
    fn test_link_names() {
        assert_eq!(known_entry("z").label, "@zlib//:z");
        assert_eq!(known_entry("-lz").label, "@zlib//:z");
        assert_eq!(known_entry("gmp").module, "gmp");
        assert!(known("m").is_none()); // the host's, a link option
        assert!(known("nosuchlibrary").is_none());
    }

    #[test]
    fn test_alternate_spellings() {
        // `libz`, the module or pkg-config name and a versioned pkg-config name find the entry.
        assert_eq!(known_entry("libz").label, "@zlib//:z");
        assert_eq!(known_entry("zlib").label, "@zlib//:z");
        assert_eq!(known_entry("libcurl").module, "curl");
        assert_eq!(known_entry("libpng16").label, "@libpng//:png");
        assert_eq!(known_entry("libssl").label, "@openssl//:ssl");
        // openssl backs ssl and crypto: the module name alone names neither.
        assert!(known("openssl").is_none());
        // ncurses backs several names and is one of them.
        assert_eq!(known_entry("ncurses").label, known_entry("tinfo").label);
    }

    #[test]
    fn test_system_libraries_are_not_modules() {
        // Windows' crypt32 is not libxcrypt with a version suffix; libpng16 is libpng.
        assert!(known("-lcrypt32").is_none());
        assert!(known("ws2_32").is_none());
        assert!(known("m").is_none());
        assert_eq!(known_entry("libpng16").module, "libpng");
    }

    #[test]
    fn test_table_entries_are_labels() {
        for (name, entry) in table().iter() {
            assert!(
                entry.label.starts_with(&format!("@{}//:", entry.module)),
                "{name}: {entry:?}"
            );
        }
    }

    #[test]
    fn test_headers_name_table_entries() {
        // The `[headers]` table: each header names one `-l` entry of the table, the entry lists its
        // headers, and a dependency label finds them (what `results` and `automake._split_deps` use).
        let headers = headers();
        assert_eq!(headers["gmp.h"], "gmp");
        assert_eq!(headers["mpfr.h"], "mpfr");
        assert_eq!(headers["curses.h"], "ncurses");
        let table = table();
        for (header, name) in headers.iter() {
            assert!(table.contains_key(name), "{header}");
            assert!(table[name].headers.contains(header), "{header}");
        }
        assert_eq!(known_entry("mpfr").headers, ["mpfr.h"]);
        assert_eq!(known_entry("pcap").headers, ["pcap.h", "pcap/pcap.h"]);
        assert_eq!(headers_of_label("@gmp//:gmp"), IndexSet::from(["gmp.h".to_string()]));
        assert_eq!(headers_of_label("@nosuch//:lib"), IndexSet::new());
    }

    #[test]
    fn test_specs_and_versions() {
        // PKG_CHECK_MODULES package lists and pkg-config's version order.
        let spec = |name: &str, op: Option<&str>, version: Option<&str>| {
            (name.to_string(), op.map(str::to_string), version.map(str::to_string))
        };
        assert_eq!(
            parse_specs("fuse3 >= 3.1 glib-2.0 libpcre2-8 = 10.42"),
            [
                spec("fuse3", Some(">="), Some("3.1")),
                spec("glib-2.0", None, None),
                spec("libpcre2-8", Some("="), Some("10.42"))
            ]
        );
        assert_eq!(
            parse_specs("ogg >= $THEORA_LIBOGG_REQ_VERSION"),
            [spec("ogg", Some(">="), Some("$THEORA_LIBOGG_REQ_VERSION"))]
        );
        let modules = |libs: Vec<Library>| libs.into_iter().map(|lib| lib.module).collect::<Vec<_>>();
        let labels = |libs: Vec<Library>| libs.into_iter().map(|lib| lib.label).collect::<Vec<_>>();
        assert_eq!(modules(must(known_pkg("alsa"))), ["alsa_lib"]);
        assert_eq!(
            labels(must(known_pkg("openssl"))),
            ["@openssl//:ssl", "@openssl//:crypto"]
        );
        assert_eq!(modules(must(known_pkg("zlib"))), ["zlib"]);
        assert_eq!(upstream_version("1.3.2.bcr.2"), "1.3.2");
        assert_eq!(upstream_version("3.16.2"), "3.16.2");
        assert!(version_satisfies("1.3.2", Some(">="), Some("1.2")));
        assert!(version_satisfies("1.3", Some(">="), Some("1.3.0")));
        assert!(!version_satisfies("1.3.2", Some(">="), Some("1.10"))); // numeric, not lexical
        assert!(version_satisfies("10.42", Some("<"), Some("10.45")));
        assert!(version_satisfies("2.0", None, None));
        assert!(!version_satisfies("1.0", Some("!="), Some("1.0")));
        // The table resolves pkg-config names the way it resolves -l names.
        assert_eq!(known_entry("zlib").module, "zlib");
        assert_eq!(known_entry("fuse3").module, "libfuse");
        assert_eq!(known_entry("freetype2").module, "freetype");
        assert!(known("glib-2.0").is_none());
    }
}
