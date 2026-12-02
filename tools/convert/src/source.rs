//! Where the sources come from: a directory, a release archive, or its URL.
//!
//! `--src https://ftp.gnu.org/gnu/gzip/gzip-1.15.tar.xz` fetches the archive
//! once into the checkout's git-ignored `.convert-cache/` and extracts it, so the command that
//! produced a conversion reproduces it from any clone of rules_cc_autoconf.

use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use sha2::{Digest, Sha256};

/// The archive names `resolve` unpacks rather than treats as a directory.
pub const ARCHIVE_SUFFIXES: [&str; 9] = [
    ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.bz2", ".tbz2", ".tar.zst", ".tar", ".zip",
];

/// The cache directory in the rules_cc_autoconf checkout, git-ignored.
pub const CACHE_DIRECTORY: &str = ".convert-cache";

/// Some mirrors (texlive.info) answer anything but a command-line downloader's
/// User-Agent with an HTML page; this is the shape they accept, with who we are.
pub const USER_AGENT: &str = "Wget/1.21 (rules_cc_autoconf-convert; +https://github.com/periareon/rules_cc_autoconf)";

/// What resolving a source can fail with.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No candidate URL answered (Python's `RuntimeError`, every failure listed).
    #[error("could not download the sources:\n  {}", failures.join("\n  "))]
    Download {
        /// `<url>: <error>` for the URL and each mirror.
        failures: Vec<String>,
    },
    /// The download does not match the integrity string it was fetched against.
    #[error("{url}: integrity mismatch (got {actual}, expected {expected})")]
    Integrity {
        /// The primary URL.
        url: String,
        /// The integrity string of what was downloaded.
        actual: String,
        /// The integrity string asked for.
        expected: String,
    },
    /// The archive could not be read or unpacked (`tarfile`'s and `zipfile`'s errors).
    #[error("{}: {message}", path.display())]
    Archive {
        /// The archive.
        path: PathBuf,
        /// What was wrong with it.
        message: String,
    },
    /// A file or directory could not be read, written or created (Python's `OSError`).
    #[error("{}: {source}", path.display())]
    Io {
        /// The file the operation was on.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// `Path.home()` found no home directory.
    #[error("Could not determine home directory.")]
    NoHome,
}

/// `result` with `path` attached to its I/O error.
fn at<T>(result: io::Result<T>, path: &Path) -> Result<T, Error> {
    result.map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Whether `spec` is a URL the converter fetches (`http://`, `https://` or `file://`).
pub fn is_url(spec: &str) -> bool {
    spec.starts_with("http://") || spec.starts_with("https://") || spec.starts_with("file://")
}

/// Whether `path` is a release archive by name (`ARCHIVE_SUFFIXES`) and a file.
pub fn is_archive(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.is_file() && ARCHIVE_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

/// Bazel's subresource integrity string of `data`: `sha256-<base64 digest>`.
pub fn integrity(data: &[u8]) -> String {
    format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(data))
    )
}

/// An environment variable, as `os.environ.get`; tests override it per thread.
fn getenv(name: &str) -> Option<String> {
    #[cfg(test)]
    if let Some(value) = tests::env_override(name) {
        return value;
    }
    std::env::var(name).ok()
}

/// `.convert-cache/sources` in the checkout `bazel run` was started from
/// (`BUILD_WORKSPACE_DIRECTORY`), so fetched archives sit next to the tool
/// and nothing lands outside the repository; the user's cache otherwise.
pub fn cache_dir() -> Result<PathBuf, Error> {
    if let Some(root) = getenv("BUILD_WORKSPACE_DIRECTORY").filter(|root| !root.is_empty()) {
        return Ok(Path::new(&root).join(CACHE_DIRECTORY).join("sources"));
    }
    let base = match getenv("XDG_CACHE_HOME").filter(|base| !base.is_empty()) {
        Some(base) => PathBuf::from(base),
        None => std::env::home_dir().ok_or(Error::NoHome)?.join(".cache"),
    };
    Ok(base.join("rules_cc_autoconf/sources"))
}

/// The archive at `url`, downloaded once into the cache (checked against
/// `expected`, a Bazel `sha256-<base64>` integrity string, when one is given).
/// `mirrors` are tried in turn when `url` cannot be reached (a registry entry's
/// `mirror_urls`); the cache entry is the primary URL's either way.
pub fn fetch(url: &str, expected: Option<&str>, mirrors: &[String]) -> Result<PathBuf, Error> {
    let tail = url.rsplit_once('/').map_or(url, |(_, tail)| tail);
    let name = tail.split('?').next().unwrap_or("");
    let name = if name.is_empty() { "archive" } else { name };
    let digest = format!("{:x}", Sha256::digest(url.as_bytes()));
    let target = cache_dir()?.join(&digest[..16]).join(name);
    if !target.is_file() {
        let parent = target.parent().unwrap_or(Path::new(""));
        at(fs::create_dir_all(parent), parent)?;
        let partial = target.with_file_name(format!("{name}.part"));
        let mut failures: Vec<String> = Vec::new();
        let mut downloaded = false;
        for candidate in std::iter::once(url).chain(mirrors.iter().map(String::as_str)) {
            match download(candidate, &partial) {
                Ok(()) => {
                    downloaded = true;
                    break;
                }
                Err(error) => {
                    failures.push(format!("{candidate}: {error}"));
                    if partial.exists() {
                        at(fs::remove_file(&partial), &partial)?;
                    }
                }
            }
        }
        if !downloaded {
            return Err(Error::Download { failures });
        }
        at(fs::rename(&partial, &target), &target)?;
    }
    if let Some(expected) = expected.filter(|expected| !expected.is_empty()) {
        let actual = integrity(&at(fs::read(&target), &target)?);
        if expected != actual {
            at(fs::remove_file(&target), &target)?;
            return Err(Error::Integrity {
                url: url.to_string(),
                actual,
                expected: expected.to_string(),
            });
        }
    }
    Ok(target)
}

/// One download attempt of `candidate` into `partial`; the error is the text Python's
/// `urllib` would give (`<urlopen error ...>`, `HTTP Error 404: Not Found`).
fn download(candidate: &str, partial: &Path) -> Result<(), String> {
    let open = || fs::File::create(partial).map_err(|error| format!("<urlopen error {}>", oserror(&error, partial)));
    if let Some(rest) = candidate.strip_prefix("file://") {
        let (host, path) = match rest.find('/') {
            Some(slash) => (&rest[..slash], &rest[slash..]),
            None => (rest, ""),
        };
        if !host.is_empty() && host != "localhost" {
            return Err("<urlopen error file:// scheme is supported only on localhost>".to_string());
        }
        let local = url2pathname(path);
        let mut source =
            fs::File::open(&local).map_err(|error| format!("<urlopen error {}>", oserror(&error, &local)))?;
        let mut out = open()?;
        return io::copy(&mut source, &mut out)
            .map(|_| ())
            .map_err(|error| format!("<urlopen error {}>", oserror(&error, partial)));
    }
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .user_agent(USER_AGENT)
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut response = agent
        .get(candidate)
        .header("User-Agent", USER_AGENT)
        .call()
        .map_err(|error| format!("<urlopen error {error}>"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "HTTP Error {}: {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        ));
    }
    let mut out = open()?;
    io::copy(&mut response.body_mut().as_reader(), &mut out)
        .map(|_| ())
        .map_err(|error| format!("<urlopen error {}>", oserror(&error, partial)))
}

/// Python's `str(OSError)`: `[Errno 2] No such file or directory: '/path'`.
fn oserror(error: &io::Error, path: &Path) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(code) => {
            let message = text.strip_suffix(&format!(" (os error {code})")).unwrap_or(&text);
            format!("[Errno {code}] {message}: '{}'", path.display())
        }
        None => format!("{text}: '{}'", path.display()),
    }
}

/// The local path of a `file://` URL's path part (`urllib.request.url2pathname`).
fn url2pathname(path: &str) -> PathBuf {
    let decoded = percent_decode(path);
    let text = String::from_utf8_lossy(&decoded).into_owned();
    if cfg!(windows) {
        let bytes = text.as_bytes();
        // `///C:/x` names the drive: the leading slash goes, as do the forward slashes.
        let text = if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
            text[1..].to_string()
        } else {
            text
        };
        return PathBuf::from(text.replace('/', "\\"));
    }
    PathBuf::from(text)
}

/// `%XX` escapes of `text` decoded (`urllib.parse.unquote_to_bytes`).
fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            out.push(value);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// The scratch directories `extract` made, removed by `remove_scratch_directories` (what
/// `atexit` did for the Python).
static SCRATCH: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Remove every scratch directory `extract` made, errors ignored; the CLI calls this before
/// exiting, as the Python's `atexit` handler did.
pub fn remove_scratch_directories() {
    let directories = std::mem::take(&mut *SCRATCH.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    for directory in directories {
        let _ = fs::remove_dir_all(directory);
    }
}

/// A fresh directory under the system's temporary directory (`tempfile.mkdtemp(prefix=...)`).
fn mkdtemp(prefix: &str) -> io::Result<PathBuf> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    static COUNTER: Mutex<u64> = Mutex::new(0);
    let base = std::env::temp_dir();
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        ^ u64::from(std::process::id()).rotate_left(32);
    loop {
        {
            let mut counter = COUNTER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *counter += 1;
            seed ^= *counter;
        }
        let mut name = prefix.to_string();
        for _ in 0..8 {
            // xorshift64: a different name each round without a random-number crate.
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            name.push(ALPHABET[(seed % ALPHABET.len() as u64) as usize] as char);
        }
        let path = base.join(name);
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// `archive` unpacked into a scratch directory, removed at exit; the one
/// top-level directory release archives have, or the scratch directory.
pub fn extract(archive: &Path) -> Result<PathBuf, Error> {
    let scratch = at(mkdtemp("rccac-src-"), &std::env::temp_dir())?;
    SCRATCH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(scratch.clone());
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.ends_with(".zip") {
        extract_zip(archive, &scratch)?;
    } else {
        extract_tar(archive, &scratch)?;
    }
    let mut entries: Vec<PathBuf> = Vec::new();
    for entry in at(fs::read_dir(&scratch), &scratch)? {
        let entry = at(entry, &scratch)?;
        if !entry.file_name().to_string_lossy().starts_with('.') {
            entries.push(entry.path());
        }
    }
    if entries.len() == 1 && entries[0].is_dir() {
        return Ok(entries.remove(0));
    }
    Ok(scratch)
}

/// `zipfile.ZipFile.extractall`: every member written under `scratch`, names sanitized the way
/// Python does (no drive, no `.`/`..`/empty parts), permissions and symlinks not reproduced.
fn extract_zip(archive: &Path, scratch: &Path) -> Result<(), Error> {
    let bad = |message: String| Error::Archive {
        path: archive.to_path_buf(),
        message,
    };
    let file = at(fs::File::open(archive), archive)?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| bad(error.to_string()))?;
    for index in 0..zip.len() {
        let mut member = zip.by_index(index).map_err(|error| bad(error.to_string()))?;
        let filename = member.name().map_err(|error| bad(error.to_string()))?.into_owned();
        let is_dir = member.is_dir();
        let mut parts: Vec<String> = filename
            .split(['/', '\\'])
            .filter(|part| !matches!(*part, "" | "." | ".."))
            .map(str::to_string)
            .collect();
        if cfg!(windows) {
            parts = sanitize_windows_parts(parts);
        }
        if parts.is_empty() && !is_dir {
            return Err(bad("Empty filename.".to_string()));
        }
        let mut target = scratch.to_path_buf();
        target.extend(parts.iter());
        if let Some(upperdirs) = target.parent()
            && !upperdirs.exists()
        {
            at(fs::create_dir_all(upperdirs), upperdirs)?;
        }
        if is_dir {
            if !target.is_dir() {
                at(fs::create_dir(&target), &target)?;
            }
            continue;
        }
        let mut out = at(fs::File::create(&target), &target)?;
        io::copy(&mut member, &mut out).map_err(|error| bad(format!("{}: {error}", filename)))?;
    }
    Ok(())
}

/// `zipfile._sanitize_windows_name`: illegal characters replaced, trailing dots and spaces
/// dropped from each part.
fn sanitize_windows_parts(parts: Vec<String>) -> Vec<String> {
    parts
        .into_iter()
        .map(|part| {
            let replaced: String = part
                .chars()
                .map(|c| if ":<>|\"?*".contains(c) { '_' } else { c })
                .collect();
            replaced.trim_end_matches(['.', ' ']).to_string()
        })
        .filter(|part| !part.is_empty())
        .collect()
}

/// The compression of a tar archive, by its magic bytes (what `tarfile.open` tries in turn).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compression {
    /// gzip (`1f 8b`).
    Gzip,
    /// bzip2 (`BZh`).
    Bzip2,
    /// xz (`fd 37 7a 58 5a 00`).
    Xz,
    /// zstd (`28 b5 2f fd`), which Python 3.14 reads and this port cannot.
    Zstd,
    /// A plain tar archive.
    None,
}

/// The compression `head` (the first bytes of an archive) announces.
fn sniff(head: &[u8]) -> Compression {
    if head.starts_with(&[0x1f, 0x8b]) {
        Compression::Gzip
    } else if head.starts_with(b"BZh") {
        Compression::Bzip2
    } else if head.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) {
        Compression::Xz
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Compression::Zstd
    } else {
        Compression::None
    }
}

/// `tarfile.open(archive).extractall(scratch, filter="data")`.
fn extract_tar(archive: &Path, scratch: &Path) -> Result<(), Error> {
    let bad = |message: String| Error::Archive {
        path: archive.to_path_buf(),
        message,
    };
    let mut file = BufReader::new(at(fs::File::open(archive), archive)?);
    let head = at(file.fill_buf(), archive)?.to_vec();
    match sniff(&head) {
        Compression::Gzip => unpack_tar(flate2::bufread::MultiGzDecoder::new(file), archive, scratch),
        Compression::Bzip2 => unpack_tar(bzip2::bufread::MultiBzDecoder::new(file), archive, scratch),
        Compression::Xz => {
            // NOTE(port): lzma-rs decompresses whole streams only, so the tar is held in memory.
            let mut data = Vec::new();
            lzma_rs::xz_decompress(&mut file, &mut data).map_err(|error| bad(format!("{error:?}")))?;
            unpack_tar(io::Cursor::new(data), archive, scratch)
        }
        Compression::Zstd => Err(bad("zstd archives are not supported by this port".to_string())),
        Compression::None => unpack_tar(file, archive, scratch),
    }
}

/// `tarfile`'s extraction with the `data` filter: members outside the destination, special
/// files and links pointing outside refused; modes limited (`0o755`, owner read and write
/// added, executable bits cleared when the owner has none); new directories `0o700`.
fn unpack_tar<R: Read>(reader: R, archive: &Path, scratch: &Path) -> Result<(), Error> {
    let bad = |message: String| Error::Archive {
        path: archive.to_path_buf(),
        message,
    };
    let mut tar = tar::Archive::new(reader);
    tar.set_preserve_permissions(false);
    tar.set_overwrite(true);
    for entry in tar.entries().map_err(|error| bad(error.to_string()))? {
        let mut entry = entry.map_err(|error| bad(error.to_string()))?;
        let name = entry
            .path()
            .map_err(|error| bad(error.to_string()))?
            .to_string_lossy()
            .into_owned();
        let kind = entry.header().entry_type();
        if kind.is_character_special() || kind.is_block_special() || kind.is_fifo() {
            return Err(bad(format!("'{name}' is a special file")));
        }
        if kind.is_hard_link() || kind.is_symlink() {
            let link = entry
                .link_name()
                .map_err(|error| bad(error.to_string()))?
                .map(|l| l.to_string_lossy().into_owned())
                .unwrap_or_default();
            if Path::new(&link).is_absolute() || link.starts_with('/') {
                return Err(bad(format!("'{name}' is a link to an absolute path")));
            }
            let link_dir = if kind.is_symlink() {
                let stripped = name.trim_end_matches('/');
                stripped.rsplit_once('/').map_or("", |(dir, _)| dir).to_string()
            } else {
                String::new()
            };
            if !stays_inside(&format!("{link_dir}/{link}")) {
                return Err(bad(format!(
                    "'{name}' would link to '{link}', which is outside the destination"
                )));
            }
        }
        let target = scratch.join(name.trim_start_matches('/'));
        let existed = target.exists();
        let mode = entry.header().mode().unwrap_or(0o644);
        if !entry.unpack_in(scratch).map_err(|error| bad(error.to_string()))? {
            return Err(bad(format!("'{name}' would be extracted outside the destination")));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if kind.is_file() || kind.is_hard_link() {
                let mut mode = mode & 0o755;
                if mode & 0o100 == 0 {
                    mode &= !0o111;
                }
                mode |= 0o600;
                at(fs::set_permissions(&target, fs::Permissions::from_mode(mode)), &target)?;
            } else if kind.is_dir() && !existed {
                at(fs::set_permissions(&target, fs::Permissions::from_mode(0o700)), &target)?;
            }
        }
        #[cfg(not(unix))]
        let _ = (existed, mode);
    }
    Ok(())
}

/// Whether a relative path stays under the directory it starts from once `..` is applied.
fn stays_inside(relative: &str) -> bool {
    let mut depth: i64 = 0;
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    true
}

/// The source directory for `spec`: a URL (fetched and extracted, `mirrors`
/// tried when it is unreachable), an archive (extracted), or a directory
/// (relative to `base`).
/// The absolute, normalized form of `path` (the converter never canonicalizes, see `paths`).
fn resolve_path(path: &Path) -> PathBuf {
    autotools::paths::absolute(path)
}

pub fn resolve(spec: &str, base: &Path, integrity: Option<&str>, mirrors: &[String]) -> Result<PathBuf, Error> {
    if is_url(spec) {
        return extract(&fetch(spec, integrity, mirrors)?);
    }
    let path = if Path::new(spec).is_absolute() {
        PathBuf::from(spec)
    } else {
        resolve_path(&base.join(spec))
    };
    if is_archive(&path) {
        return extract(&path);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::*;

    thread_local! {
        /// Environment variables this thread's test set (`monkeypatch.setenv`).
        static ENV: RefCell<BTreeMap<String, Option<String>>> = const { RefCell::new(BTreeMap::new()) };
    }

    /// The value a test gave `name`, if any (an entry of `None` unsets it).
    pub(super) fn env_override(name: &str) -> Option<Option<String>> {
        ENV.with(|env| env.borrow().get(name).cloned())
    }

    /// `monkeypatch.setenv`, for this thread.
    fn setenv(name: &str, value: &str) {
        ENV.with(|env| env.borrow_mut().insert(name.to_string(), Some(value.to_string())));
    }

    /// `Path.as_uri()` of an absolute path: `file:///D:/x` on Windows, `file:///x` elsewhere.
    fn as_uri(path: &Path) -> String {
        let mut out = String::from("file://");
        let text = path.to_string_lossy().replace('\\', "/");
        let text = if text.starts_with('/') {
            text
        } else {
            format!("/{text}")
        };
        for byte in text.as_bytes() {
            if byte.is_ascii_alphanumeric() || b"_.-~/:".contains(byte) {
                out.push(*byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    }

    /// How many files named `name` lie under `root` (`len(list(root.rglob(name)))`).
    fn count_named(root: &Path, name: &str) -> usize {
        let mut count = 0;
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.file_name().is_some_and(|n| n == name) {
                    count += 1;
                }
                if path.is_dir() {
                    count += count_named(&path, name);
                }
            }
        }
        count
    }

    /// A gzip'd tar of one file, `demo-1.0/configure.ac` (the test module's `_archive`).
    fn archive(directory: &Path, name: &str) -> PathBuf {
        let archive = directory.join(name);
        let file = fs::File::create(&archive).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let data = b"AC_INIT([demo], [1.0])\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "demo-1.0/configure.ac", &data[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
        archive
    }

    #[test]
    fn test_directory_archive_and_file_url() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = autotools::paths::absolute(tmp.path());
        fs::create_dir(tmp_path.join("proj")).unwrap();
        assert_eq!(resolve("proj", &tmp_path, None, &[]).unwrap(), tmp_path.join("proj"));
        let archive = archive(&tmp_path, "demo-1.0.tar.gz");
        let extracted = resolve(archive.to_str().unwrap(), &tmp_path, None, &[]).unwrap();
        assert_eq!(extracted.file_name().unwrap(), "demo-1.0"); // the single top-level directory
        assert!(extracted.join("configure.ac").is_file());
        let cache = tmp_path.join("cache");
        setenv("BUILD_WORKSPACE_DIRECTORY", cache.to_str().unwrap());
        let url = as_uri(&archive);
        let fetched = resolve(&url, &tmp_path, None, &[]).unwrap();
        assert!(fetched.join("configure.ac").is_file());
        assert_eq!(count_named(&cache, "demo-1.0.tar.gz"), 1); // cached once
        resolve(&url, &tmp_path, None, &[]).unwrap();
        let failed = resolve(&url, &tmp_path, Some("sha256-AAAA"), &[]).unwrap_err();
        assert!(matches!(failed, Error::Integrity { .. }), "{failed}");
        for scratch in [extracted, fetched] {
            fs::remove_dir_all(scratch.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn test_mirrors_when_the_url_is_unreachable() {
        // A registry entry's mirror_urls are tried when the primary URL fails; the download is
        // cached under the primary URL, and every failure is reported when no mirror answers.
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = autotools::paths::absolute(tmp.path());
        let archive = archive(&tmp_path, "demo-1.0.tar.gz");
        let missing = as_uri(&tmp_path.join("nowhere").join("demo-1.0.tar.gz"));
        let cache = tmp_path.join("cache");
        setenv("BUILD_WORKSPACE_DIRECTORY", cache.to_str().unwrap());
        let mirrors = vec![as_uri(&archive)];
        let fetched = resolve(&missing, &tmp_path, None, &mirrors).unwrap();
        assert!(fetched.join("configure.ac").is_file());
        assert_eq!(count_named(&cache, "demo-1.0.tar.gz"), 1);
        let elsewhere = as_uri(&tmp_path.join("elsewhere").join("x.tar.gz"));
        let failed = resolve(&elsewhere, &tmp_path, None, &[missing]).unwrap_err();
        assert!(matches!(failed, Error::Download { .. }), "{failed}");
        let text = failed.to_string();
        assert!(text.contains("elsewhere"), "{text}");
        assert!(text.contains("nowhere"), "{text}");
        fs::remove_dir_all(fetched.parent().unwrap()).unwrap();
    }

    #[test]
    fn integrity_and_names() {
        assert_eq!(integrity(b""), "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=");
        assert!(is_url("file:///x"));
        assert!(!is_url("ftp://x"));
        if cfg!(unix) {
            assert_eq!(url2pathname("/a%20b/c"), PathBuf::from("/a b/c"));
        }
        assert_eq!(sniff(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]), Compression::Xz);
    }
}
