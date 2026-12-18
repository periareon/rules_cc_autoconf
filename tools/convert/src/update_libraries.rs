//! Regenerate `libraries.toml`: the C libraries a configure script links by `-l` name that the
//! Bazel Central Registry provides as modules, with each module's latest version and the library
//! target its overlay defines.
//!
//! `CANDIDATES` maps the `-l` names autoconf projects use to the registry modules that may
//! provide them (the first that exists wins: `ssl` is openssl before boringssl).  The registry is
//! scanned for the module's latest version and its overlay `BUILD.bazel`; a module whose BUILD
//! files live inside the archive or a patch has no overlay to read, so it is skipped with a
//! message rather than guessed, unless `SHIPPED_TARGETS` names the target its archive defines.
//! Names the host provides (`m`, `dl`, `rt`, `pthread`) are not here: they are link options, not
//! modules.
//!
//! A module keeps the upstream release the table already holds and takes its newest `.bcr.N`;
//! `--allow-upstream <module>` lets one move to a newer upstream release.
//!
//! Usage: `bazel run //tools/convert:update_libraries`, which reads the public registry at
//! https://bcr.bazel.build; `--registry <bazel-central-registry clone>` reads a clone's
//! `origin/main` instead (a fork with entries not published yet).

use std::io::Read as _;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use clap::Parser;
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use thiserror::Error;

use crate::index::workspace_root;
use crate::libraries::{self, upstream_version};
use crate::source::USER_AGENT;
use crate::tomlout::{self, Value};

/// The command that regenerates the table, named in its header.
pub const UPDATE_COMMAND: &str = "bazel run //tools/convert:update_libraries";

/// The public registry's URL, as a literal so that `--help` can name it (`concat!` takes no
/// constants).
macro_rules! public_registry {
    () => {
        "https://bcr.bazel.build"
    };
}

/// The registry read when `--registry` names no clone.
pub const PUBLIC_REGISTRY: &str = public_registry!();

/// The Python module's docstring, the parser's description for `--help`.
const DESCRIPTION: &str = "Regenerate `libraries.toml`: the C libraries a configure script links by `-l` name that the
Bazel Central Registry provides as modules, with each module's latest version and the library
target its overlay defines.

`CANDIDATES` maps the `-l` names autoconf projects use to the registry modules that may
provide them (the first that exists wins: `ssl` is openssl before boringssl).  The registry is
scanned for the module's latest version and its overlay `BUILD.bazel`; a module whose BUILD
files live inside the archive or a patch has no overlay to read, so it is skipped with a
message rather than guessed, unless `SHIPPED_TARGETS` names the target its archive defines.  Names the host provides (`m`, `dl`, `rt`, `pthread`) are not
here: they are link options, not modules.

A module keeps the upstream release the table already holds and takes its newest `.bcr.N`;
`--allow-upstream <module>` lets one move to a newer upstream release.

Usage: `bazel run //tools/convert:update_libraries`, which reads the public registry at
https://bcr.bazel.build; `--registry <bazel-central-registry clone>` reads a clone's
`origin/main` instead (a fork with entries not published yet).
";

/// The `-l` names autoconf projects use and the registry modules that may provide each, in
/// the order tried (the first that exists wins).
pub static CANDIDATES: LazyLock<IndexMap<&'static str, Vec<&'static str>>> = LazyLock::new(|| {
    IndexMap::from([
        // compression
        ("z", vec!["zlib"]),
        ("bz2", vec!["bzip2"]),
        ("lzma", vec!["xz"]),
        ("zstd", vec!["zstd"]),
        ("lz4", vec!["lz4"]),
        ("brotlidec", vec!["brotli"]),
        ("brotlienc", vec!["brotli"]),
        ("zip", vec!["libzip"]),
        ("zzip", vec!["zziplib"]),
        ("archive", vec!["libarchive"]),
        // arithmetic
        ("gmp", vec!["gmp"]),
        ("mpfr", vec!["mpfr"]),
        ("mpc", vec!["mpc"]),
        // text, parsing, data
        ("ffi", vec!["libffi"]),
        ("pcre2-8", vec!["pcre2"]),
        ("pcre", vec!["pcre"]),
        ("re2", vec!["re2"]),
        ("expat", vec!["expat"]),
        ("xml2", vec!["libxml2"]),
        ("xslt", vec!["libxslt"]),
        ("yaml", vec!["libyaml", "yaml"]),
        ("json-c", vec!["json-c"]),
        ("jansson", vec!["jansson"]),
        ("cjson", vec!["cjson"]),
        ("icuuc", vec!["icu"]),
        ("icui18n", vec!["icu"]),
        ("iconv", vec!["libiconv"]),
        ("intl", vec!["gettext"]),
        ("unistring", vec!["libunistring"]),
        ("idn2", vec!["libidn2"]),
        ("psl", vec!["libpsl"]),
        ("popt", vec!["popt"]),
        ("argp", vec!["argp-standalone"]),
        ("magic", vec!["file"]),
        ("tre", vec!["tre"]),
        ("protobuf", vec!["protobuf"]),
        ("protobuf-c", vec!["protobuf-c"]),
        // crypto, tls
        ("ssl", vec!["openssl", "boringssl"]),
        ("crypto", vec!["openssl", "boringssl"]),
        ("gnutls", vec!["gnutls"]),
        ("nettle", vec!["nettle"]),
        ("hogweed", vec!["nettle"]),
        ("gcrypt", vec!["libgcrypt"]),
        ("gpg-error", vec!["libgpg-error"]),
        ("sodium", vec!["libsodium"]),
        ("mbedtls", vec!["mbedtls"]),
        ("mbedcrypto", vec!["mbedtls"]),
        ("crypt", vec!["libxcrypt"]),
        // networking
        ("curl", vec!["curl"]),
        ("nghttp2", vec!["nghttp2"]),
        ("ssh2", vec!["libssh2"]),
        ("ssh", vec!["libssh"]),
        ("pcap", vec!["libpcap"]),
        ("microhttpd", vec!["libmicrohttpd"]),
        ("websockets", vec!["libwebsockets"]),
        ("mosquitto", vec!["mosquitto"]),
        ("zmq", vec!["libzmq"]),
        ("czmq", vec!["czmq"]),
        ("hiredis", vec!["hiredis"]),
        ("pq", vec!["postgres", "libpq"]),
        ("mysqlclient", vec!["mysql"]),
        // event loops
        ("event", vec!["libevent"]),
        ("event_core", vec!["libevent"]),
        ("ev", vec!["libev"]),
        ("uv", vec!["libuv"]),
        // storage
        ("sqlite3", vec!["sqlite3", "sqlite"]),
        ("leveldb", vec!["leveldb"]),
        ("rocksdb", vec!["rocksdb"]),
        ("lmdb", vec!["lmdb"]),
        ("maxminddb", vec!["libmaxminddb"]),
        ("snappy", vec!["snappy"]),
        // terminal
        ("ncurses", vec!["ncurses"]),
        ("ncursesw", vec!["ncurses"]),
        ("tinfo", vec!["ncurses"]),
        ("termcap", vec!["ncurses"]),
        ("readline", vec!["readline"]),
        ("edit", vec!["libedit"]),
        // system
        ("cap", vec!["libcap"]),
        ("selinux", vec!["libselinux"]),
        ("acl", vec!["acl"]),
        ("attr", vec!["attr"]),
        ("uuid", vec!["libuuid", "util-linux"]),
        ("mount", vec!["util-linux"]),
        ("blkid", vec!["util-linux"]),
        ("udev", vec!["libudev", "eudev"]),
        ("systemd", vec!["systemd"]),
        ("dbus-1", vec!["dbus"]),
        ("seccomp", vec!["libseccomp"]),
        ("kmod", vec!["kmod"]),
        ("numa", vec!["numactl"]),
        ("hwloc", vec!["hwloc"]),
        ("fuse", vec!["libfuse"]),
        ("fuse3", vec!["libfuse"]),
        ("usb-1.0", vec!["libusb"]),
        ("gpiod", vec!["libgpiod"]),
        ("elf", vec!["elfutils", "libelf"]),
        ("dw", vec!["elfutils"]),
        ("unwind", vec!["libunwind"]),
        ("bfd", vec!["binutils"]),
        ("iberty", vec!["binutils"]),
        ("ltdl", vec!["libtool"]),
        // images, fonts, graphics
        ("png", vec!["libpng"]),
        ("jpeg", vec!["libjpeg-turbo", "libjpeg"]),
        ("turbojpeg", vec!["libjpeg-turbo"]),
        ("tiff", vec!["libtiff"]),
        ("gif", vec!["giflib"]),
        ("webp", vec!["libwebp"]),
        ("de265", vec!["libde265"]),
        ("heif", vec!["libheif"]),
        ("gd", vec!["libgd"]),
        ("freetype", vec!["freetype"]),
        ("fontconfig", vec!["fontconfig"]),
        ("harfbuzz", vec!["harfbuzz"]),
        ("pixman-1", vec!["pixman"]),
        ("cairo", vec!["cairo"]),
        ("X11", vec!["libx11"]),
        ("xcb", vec!["libxcb"]),
        ("xkbcommon", vec!["xkbcommon"]),
        ("GL", vec!["mesa"]),
        ("vulkan", vec!["vulkan"]),
        ("SDL2", vec!["sdl2"]),
        ("SDL3", vec!["sdl3"]),
        // audio, video
        ("ogg", vec!["libogg"]),
        ("vorbis", vec!["libvorbis"]),
        ("FLAC", vec!["flac"]),
        ("opus", vec!["opus"]),
        ("mp3lame", vec!["lame"]),
        ("sndfile", vec!["libsndfile"]),
        ("asound", vec!["alsa_lib"]),
        ("pulse", vec!["pulseaudio"]),
        ("x264", vec!["x264"]),
        ("x265", vec!["x265"]),
        ("avcodec", vec!["ffmpeg"]),
        ("avformat", vec!["ffmpeg"]),
        ("avutil", vec!["ffmpeg"]),
        // glib
        ("glib-2.0", vec!["glib"]),
        ("gobject-2.0", vec!["glib"]),
        ("gio-2.0", vec!["glib"]),
    ])
});

/// Modules whose archive ships its own BUILD files (no overlay in the registry to read), with
/// the library target that archive defines, checked by hand against the release the registry
/// points at.  Keyed by module, valued by target name.
pub static SHIPPED_TARGETS: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("pcre2", "pcre2"),               // pcre2-<version>/BUILD.bazel: cc_library(name = "pcre2")
        ("libmaxminddb", "libmaxminddb"), // add_build_file.patch: cc_library(name = "libmaxminddb")
    ])
});

/// The header a probe includes to use a library, by the `-l` name of `CANDIDATES` it stands
/// for: a configure check whose program includes one of these compiles and links against that
/// library (`#include <gmp.h>` in gawk's MPFR probe), and a public header of a converted project
/// including one keeps the library among its `deps` rather than its `implementation_deps`.  One
/// owner per header: where several `-l` names share one (ncurses, ncursesw and tinfo all install
/// curses.h), the name a probe including it most plausibly means.  Only the identifying public
/// header of each library, not everything it installs, so that a project's own header of the same
/// name does not pass for it.  Emitted as the `[headers]` table; a header whose library the
/// registry scan did not resolve is left out with a message.
pub static HEADERS: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("archive.h", "archive"),
        ("bzlib.h", "bz2"),
        ("curl/curl.h", "curl"),
        ("curses.h", "ncurses"),
        ("expat.h", "expat"),
        ("ffi.h", "ffi"),
        ("gmp.h", "gmp"),
        ("lz4.h", "lz4"),
        ("lzma.h", "lzma"),
        ("mpc.h", "mpc"),
        ("mpfr.h", "mpfr"),
        ("ncurses.h", "ncurses"),
        ("openssl/ssl.h", "ssl"),
        ("pcap.h", "pcap"),
        ("maxminddb.h", "maxminddb"),
        ("pcap/pcap.h", "pcap"),
        ("pcre.h", "pcre"),
        ("pcre2.h", "pcre2-8"),
        ("png.h", "png"),
        ("readline/readline.h", "readline"),
        ("sqlite3.h", "sqlite3"),
        ("sys/capability.h", "cap"),
        ("uuid/uuid.h", "uuid"),
        ("zip.h", "zip"),
        ("zlib.h", "z"),
        ("zstd.h", "zstd"),
    ])
});

/// A library rule or alias and its name, in a BUILD file or inside a generated `autoconf.bzl`'s
/// macro (indented, `native.alias(`): the converter's overlays declare their public names there.
static LIBRARY_RULE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*(?:native\.)?(?:cc_library|alias|cc_shared_library|cc_import)\(\s*\n\s*name = "([^"]+)""#)
        .expect("the library rule pattern is valid")
});

/// Why the registry could not be read or understood.  The Python raises for each of these and
/// stops with a traceback; the port stops with the message.
#[derive(Debug, Error)]
pub enum Error {
    /// The public registry answered with something other than a file or a 404, or could not be
    /// reached (`RuntimeError` in the Python, so that no network does not read as "no such
    /// module" and silently drop libraries from the table).
    #[error("{0}")]
    Runtime(String),
    /// `git` could not be run at all (not finding it is an `OSError` in the Python, distinct
    /// from a failing `git show`, which is "no such file").
    #[error("{0}")]
    Os(String),
    /// A module's `metadata.json` is not the JSON the scan expects.
    #[error("modules/{module}/metadata.json: {message}")]
    Metadata {
        /// The module whose metadata could not be read.
        module: String,
        /// What was wrong with it.
        message: String,
    },
}

/// A registry file by its path under the registry root (`modules/zlib/metadata.json`); None when
/// the registry has no such file.
pub type Reader = Box<dyn Fn(&str) -> Result<Option<String>, Error>>;

/// Python's `str(OSError)` for a failed spawn: `[Errno 2] No such file or directory: 'git'`.
fn oserror(error: &std::io::Error, what: &str) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(code) => {
            let message = text.strip_suffix(&format!(" (os error {code})")).unwrap_or(&text);
            format!("[Errno {code}] {message}: '{what}'")
        }
        None => format!("{text}: '{what}'"),
    }
}

/// Files of a clone's `origin/main` (the working tree may sit on another branch).
pub fn clone_reader(registry: &Path) -> Reader {
    let registry = registry.to_path_buf();
    Box::new(move |path: &str| {
        let output = Command::new("git")
            .arg("-C")
            .arg(&registry)
            .arg("show")
            .arg(format!("origin/main:{path}"))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|error| Error::Os(oserror(&error, "git")))?;
        if !output.status.success() {
            return Ok(None);
        }
        // `text=True`: decoded as text with universal newlines.
        let text = String::from_utf8(output.stdout)
            .map_err(|error| Error::Os(format!("git show origin/main:{path}: {error}")))?;
        Ok(Some(text.replace("\r\n", "\n").replace('\r', "\n")))
    })
}

/// Files of a registry served over HTTP, the public one by default.  A missing file is a
/// 404; anything else (no network, a server error) is raised rather than read as "no such
/// module", which would silently drop libraries from the table.
pub fn public_reader(base_url: &str) -> Reader {
    let base_url = base_url.to_string();
    Box::new(move |path: &str| {
        let url = format!("{base_url}/{path}");
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .user_agent(USER_AGENT)
            .build();
        let agent = ureq::Agent::new_with_config(config);
        let mut response = agent
            .get(&url)
            .header("User-Agent", USER_AGENT)
            .call()
            .map_err(|error| Error::Runtime(format!("{url}: <urlopen error {error}>")))?;
        let status = response.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(Error::Runtime(format!("{url}: HTTP {}", status.as_u16())));
        }
        let mut body = Vec::new();
        response
            .body_mut()
            .as_reader()
            .read_to_end(&mut body)
            .map_err(|error| Error::Runtime(format!("{url}: <urlopen error {error}>")))?;
        // NOTE(port): a body that is not UTF-8 is a `UnicodeDecodeError` traceback in the Python.
        let text = String::from_utf8(body).map_err(|error| Error::Runtime(format!("{url}: {error}")))?;
        Ok(Some(text))
    })
}

/// The overlay target that is the library: named after the `-l` name or the module.
fn target_for(lib: &str, module: &str, names: &[String]) -> Option<String> {
    let short = module.strip_prefix("lib").unwrap_or(module);
    let candidates = [
        lib.to_string(),
        lib.replace('-', "_"),
        module.to_string(),
        short.to_string(),
        format!("lib{lib}"),
        format!("lib{short}"),
    ];
    candidates
        .into_iter()
        .find(|candidate| names.iter().any(|name| name == candidate))
}

/// The version to record: the newest `.bcr.N` of the upstream release the table holds
/// (`held`), or the newest of all for a module the table does not hold yet or that
/// `allow_upstream` frees; with the newer upstream release left alone, if any, for the
/// message.  Moving a library to another upstream release is a decision made per module.
fn newest(versions: &[String], held: Option<&str>, allow_upstream: bool) -> (String, Option<String>) {
    let newest = versions
        .last()
        .expect("the caller skips a module without versions")
        .clone();
    let Some(held) = held else {
        return (newest, None);
    };
    if allow_upstream || upstream_version(&newest) == upstream_version(held) {
        return (newest, None);
    }
    let same = versions.iter().rfind(|v| upstream_version(v) == upstream_version(held));
    (same.cloned().unwrap_or_else(|| held.to_string()), Some(newest))
}

/// Python's `repr()` of a str: single quotes unless the text has one and no double quote.
fn repr_str(text: &str) -> String {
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

/// Python's `repr()` of a list of str: `['openssl', 'boringssl']`.
fn repr_list(items: &[&str]) -> String {
    let parts: Vec<String> = items.iter().map(|item| repr_str(item)).collect();
    format!("[{}]", parts.join(", "))
}

/// The versions of a module's `metadata.json` that are not yanked, in the file's order.
fn versions_of(module: &str, metadata: &str) -> Result<Vec<String>, Error> {
    let fail = |message: String| Error::Metadata {
        module: module.to_string(),
        message,
    };
    let data: serde_json::Value = serde_json::from_str(metadata).map_err(|error| fail(error.to_string()))?;
    let yanked: IndexSet<&str> = data
        .get("yanked_versions")
        .and_then(serde_json::Value::as_object)
        .map(|yanked| yanked.keys().map(String::as_str).collect())
        .unwrap_or_default();
    let versions = data
        .get("versions")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| fail("no \"versions\" list".to_string()))?;
    let mut out = Vec::with_capacity(versions.len());
    for version in versions {
        let version = version
            .as_str()
            .ok_or_else(|| fail(format!("a version that is not a string: {version}")))?;
        if !yanked.contains(version) {
            out.push(version.to_string());
        }
    }
    Ok(out)
}

/// The resolved table and the messages for what could not be resolved, from the registry
/// `show` reads; `current` is module -> the version the table holds now, `allow_upstream` the
/// modules that may change upstream release.  Each entry of the table is the row written for it:
/// `module`, `version` and `label`.
#[allow(clippy::type_complexity)]
pub fn scan(
    show: &dyn Fn(&str) -> Result<Option<String>, Error>,
    current: Option<&IndexMap<String, String>>,
    allow_upstream: Option<&IndexSet<String>>,
) -> Result<(IndexMap<String, IndexMap<String, String>>, Vec<String>), Error> {
    let mut table: IndexMap<String, IndexMap<String, String>> = IndexMap::new();
    let mut messages: Vec<String> = Vec::new();
    for (lib, modules) in CANDIDATES.iter() {
        let mut resolved = false;
        for module in modules {
            let Some(metadata) = show(&format!("modules/{module}/metadata.json"))? else {
                continue;
            };
            let versions = versions_of(module, &metadata)?;
            if versions.is_empty() {
                continue;
            }
            let held = current.and_then(|current| current.get(*module)).map(String::as_str);
            let freed = allow_upstream.is_some_and(|allowed| allowed.contains(*module));
            let (version, newer) = newest(&versions, held, freed);
            if let Some(newer) = newer {
                messages.push(format!(
                    "{lib}: the registry has {module} {newer}; the table stays on {version} \
                     (pass --allow-upstream {module} to move)"
                ));
            }
            let overlay = show(&format!("modules/{module}/{version}/overlay/BUILD.bazel"))?;
            let row = |target: &str| {
                IndexMap::from([
                    ("module".to_string(), module.to_string()),
                    ("version".to_string(), version.clone()),
                    ("label".to_string(), format!("@{module}//:{target}")),
                ])
            };
            let Some(overlay) = overlay else {
                if let Some(shipped) = SHIPPED_TARGETS.get(*module) {
                    table.insert(lib.to_string(), row(shipped));
                } else {
                    messages.push(format!(
                        "{lib}: {module} {version} keeps its BUILD files in the archive or a patch; \
                         no overlay to read the library target from"
                    ));
                }
                resolved = true;
                break;
            };
            // A generated overlay declares its targets in autoconf.bzl; BUILD.bazel keeps the
            // hand-written ones (and the names earlier versions exported, as aliases).
            let autoconf_bzl = show(&format!("modules/{module}/{version}/overlay/autoconf.bzl"))?.unwrap_or_default();
            let names: Vec<String> = LIBRARY_RULE_RE
                .captures_iter(&autoconf_bzl)
                .chain(LIBRARY_RULE_RE.captures_iter(&overlay))
                .map(|captures| captures[1].to_string())
                .collect();
            match target_for(lib, module, &names) {
                Some(target) => {
                    table.insert(lib.to_string(), row(&target));
                }
                None => messages.push(format!(
                    "{lib}: {module} {version}'s overlay has no target named after the library"
                )),
            }
            resolved = true;
            break;
        }
        if !resolved {
            messages.push(format!("{lib}: no registry module among {}", repr_list(modules)));
        }
    }
    Ok((table, messages))
}

/// `Path.expanduser()`: a leading `~` is the home directory.
fn expanduser(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if text != "~" && !text.starts_with("~/") {
        // NOTE(port): `~user` forms are left as they are.
        return path.to_path_buf();
    }
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => Path::new(&home).join(text.strip_prefix("~/").unwrap_or("")),
        _ => path.to_path_buf(),
    }
}

/// Python's `str(Path)`: the path with `.` segments and repeated separators dropped.
fn path_text(path: &Path) -> String {
    let mut out = String::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push_str(&prefix.as_os_str().to_string_lossy()),
            Component::RootDir => out.push(MAIN_SEPARATOR),
            Component::CurDir => {}
            Component::ParentDir | Component::Normal(_) => {
                if !out.is_empty() && !out.ends_with(MAIN_SEPARATOR) {
                    out.push(MAIN_SEPARATOR);
                }
                out.push_str(&component.as_os_str().to_string_lossy());
            }
        }
    }
    if out.is_empty() { ".".to_string() } else { out }
}

/// The command line of `bazel run //tools/convert:update_libraries`.
#[derive(Parser, Debug)]
#[command(name = "update_libraries", about = DESCRIPTION)]
struct Cli {
    /// A clone of bazelbuild/bazel-central-registry to read instead of the public registry.
    #[arg(
        long,
        help = concat!("a clone of bazelbuild/bazel-central-registry to read instead of ", public_registry!())
    )]
    registry: Option<PathBuf>,
    /// The workspace whose `tools/convert/libraries.toml` is written; the checkout `bazel run`
    /// started from by default.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// let this module move to a newer upstream release; by default a module keeps the
    /// upstream release the table holds and takes only its newest `.bcr.N`
    #[arg(long, value_name = "MODULE")]
    allow_upstream: Vec<String>,
}

/// Regenerate tools/convert/libraries.toml from the public registry or a clone.  `args` are
/// the command line's arguments after the program name; the result is the exit status.
/// The absolute, normalized form of `path` (the converter never canonicalizes, see `paths`).
fn resolve(path: &Path) -> PathBuf {
    autotools::paths::absolute(path)
}

pub fn main(args: &[String]) -> i32 {
    let argv = std::iter::once("update_libraries".to_string()).chain(args.iter().cloned());
    let cli = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(error) => {
            // NOTE(port): clap's usage and help text, not argparse's; the exit status matches
            // (0 for --help, 2 for a bad command line).
            let _ = error.print();
            return error.exit_code();
        }
    };
    let workspace = workspace_root(cli.workspace.as_deref());
    let current: IndexMap<String, String> = match libraries::try_table() {
        Ok(table) => table
            .values()
            .map(|entry| (entry.module.clone(), entry.version.clone()))
            .collect(),
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let show: Reader = match &cli.registry {
        Some(registry) => clone_reader(&resolve(&expanduser(registry))),
        None => public_reader(PUBLIC_REGISTRY),
    };
    let allow_upstream: IndexSet<String> = cli.allow_upstream.iter().cloned().collect();
    let (table, mut messages) = match scan(&show, Some(&current), Some(&allow_upstream)) {
        Ok(found) => found,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let target = workspace.join("tools/convert/libraries.toml");
    let mut libs: Vec<&String> = table.keys().collect();
    libs.sort();
    let rows: IndexMap<String, IndexMap<String, Value>> = libs
        .into_iter()
        .map(|lib| {
            let entry = table[lib]
                .iter()
                .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
                .collect();
            (lib.clone(), entry)
        })
        .collect();
    let mut header_names: Vec<(&str, &str)> = HEADERS.iter().map(|(h, l)| (*h, *l)).collect();
    header_names.sort();
    let headers: IndexMap<String, Value> = header_names
        .into_iter()
        .filter(|(_, lib)| table.contains_key(*lib))
        .map(|(header, lib)| (header.to_string(), Value::from(lib)))
        .collect();
    messages.extend(
        HEADERS
            .iter()
            .filter(|(_, lib)| !table.contains_key(**lib))
            .map(|(header, lib)| format!("{header}: its library {lib} is not in the table; left out")),
    );
    let text = tomlout::header(
        UPDATE_COMMAND,
        "C libraries by `-l` name and the Bazel Central Registry modules that \
         provide them, each module's latest version and verified library target, and the \
         headers that identify them",
    ) + "\n"
        + &tomlout::tables("libraries", &rows).expect("strings always have a TOML form")
        + "\n"
        + &tomlout::table("headers", &headers).expect("strings always have a TOML form");
    if let Err(error) = std::fs::write(&target, text) {
        eprintln!("{}: {error}", path_text(&target));
        return 1;
    }
    for message in &messages {
        eprintln!("{message}");
    }
    println!(
        "{}: {} libraries ({} candidates unresolved)",
        path_text(&target),
        table.len(),
        messages.len()
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registry of just `files`, by path; what the clone and the public readers return.
    fn registry(files: &[(&str, &str)]) -> Reader {
        let files: IndexMap<String, String> = files
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect();
        Box::new(move |path: &str| Ok(files.get(path).cloned()))
    }

    fn row(module: &str, version: &str, label: &str) -> IndexMap<String, String> {
        IndexMap::from([
            ("module".to_string(), module.to_string()),
            ("version".to_string(), version.to_string()),
            ("label".to_string(), label.to_string()),
        ])
    }

    /// A module stays on the upstream release the table holds and takes its newest `.bcr.N`;
    /// the library target comes from that version's overlay, generated (`autoconf.bzl`) or
    /// hand-written.
    #[test]
    fn test_scan_reads_the_newest_overlay_of_the_held_release() {
        let files = registry(&[
            (
                "modules/zlib/metadata.json",
                "{\"versions\": [\"1.3.1\", \"1.3.1.bcr.5\", \"1.3.2\", \"1.3.2.bcr.2\"], \
                 \"yanked_versions\": {\"1.3.2.bcr.2\": \"broken\"}}",
            ),
            (
                "modules/zlib/1.3.1.bcr.5/overlay/BUILD.bazel",
                "cc_library(\n    name = \"z\",\n)\n",
            ),
            (
                "modules/zlib/1.3.2/overlay/BUILD.bazel",
                "load(\"autoconf.bzl\", \"targets\")\n",
            ),
            (
                "modules/zlib/1.3.2/overlay/autoconf.bzl",
                "def targets():\n    native.alias(\n        name = \"z\",\n    )\n",
            ),
        ]);
        let held = IndexMap::from([("zlib".to_string(), "1.3.1.bcr.2".to_string())]);
        let (table, messages) = scan(&files, Some(&held), None).unwrap();
        assert_eq!(table["z"], row("zlib", "1.3.1.bcr.5", "@zlib//:z"));
        assert!(
            messages
                .iter()
                .any(|m| m.contains("the registry has zlib 1.3.2; the table stays on 1.3.1.bcr.5"))
        );
        let allow = IndexSet::from(["zlib".to_string()]);
        let (table, _) = scan(&files, Some(&held), Some(&allow)).unwrap();
        assert_eq!(table["z"]["version"], "1.3.2"); // the yanked bcr.2 is skipped; the target read from autoconf.bzl
        let (table, _) = scan(&files, None, None).unwrap(); // not held yet: the newest
        assert_eq!(table["z"]["version"], "1.3.2");
        let (_, messages) = scan(&registry(&[]), None, None).unwrap();
        assert!(messages.contains(&"z: no registry module among ['zlib']".to_string()));
    }
}
