//! Regenerate `index.toml`, a snapshot of the hand ports' packages and targets, and the port
//! mirror test.
//!
//! The converter resolves macro names to existing targets by reading the BUILD files of
//! `//gnulib/m4/*`, `//autoconf/macros/*` and `//gnulib/macros/*`.  Those files are private to
//! their packages, so tests (and `bazel run` outside a checkout) use this snapshot instead;
//! `bazel run //tools/convert` compares it with the checkout and warns when it is stale.
//!
//! Usage: `bazel run //tools/convert:update_index` from a clone.

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};
use std::process::{Command, Stdio};

use clap::Parser;

use crate::autotools::rlocation;
use crate::emit::render_package;
use crate::index::{PortIndex, workspace_root};
use crate::ports::{MIRROR_TEST_PACKAGE, PortSnapshot, mirror_test_package};

/// The command that regenerates the snapshot and the mirror package, named in their headers.
pub const COMMAND: &str = "bazel run //tools/convert:update_index";

/// The description `--help` shows (argparse's `description=__doc__`).
const DESCRIPTION: &str =
    "Regenerate `index.toml`, a snapshot of the hand ports' packages and targets, and the port mirror test.

The converter resolves macro names to existing targets by reading the BUILD
files of `//gnulib/m4/*`, `//autoconf/macros/*` and `//gnulib/macros/*`.
Those files are private to their packages, so tests (and `bazel run` outside
a checkout) use this snapshot instead; `bazel run //tools/convert` compares
it with the checkout and warns when it is stale.

Usage: `bazel run //tools/convert:update_index` from a clone.";

/// `os.defpath`: where `shutil.which` looks when there is no `PATH`.
#[cfg(windows)]
const DEFPATH: &str = ".;C:\\bin";
/// `os.defpath`: where `shutil.which` looks when there is no `PATH`.
#[cfg(not(windows))]
const DEFPATH: &str = "/bin:/usr/bin";

/// Whether `path` is a file this process may execute (`os.access(path, X_OK)` on a regular file).
fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The file names `cmd` may be found under: itself, and on Windows itself with each `PATHEXT`
/// extension.
fn candidates(cmd: &str) -> Vec<String> {
    let mut out = vec![cmd.to_string()];
    if cfg!(windows) {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        for ext in pathext.split(';').filter(|ext| !ext.is_empty()) {
            out.push(format!("{cmd}{ext}"));
        }
    }
    out
}

/// `shutil.which(cmd)` over `path`: a command with a directory part is checked as it is, any
/// other in every directory of `path` in order; the first executable file wins.
fn which_in(cmd: &str, path: &OsStr) -> Option<PathBuf> {
    if Path::new(cmd)
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        return candidates(cmd)
            .into_iter()
            .map(PathBuf::from)
            .find(|candidate| is_executable(candidate));
    }
    for directory in std::env::split_paths(path) {
        for candidate in candidates(cmd) {
            let found = directory.join(candidate);
            if is_executable(&found) {
                return Some(found);
            }
        }
    }
    None
}

/// `shutil.which(cmd)`: the command on `PATH` (`os.defpath` without one), None when absent.
fn which(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from(DEFPATH));
    which_in(cmd, &path)
}

/// The buildifier the generated BUILD is formatted with: the prebuilt one in the runfiles
/// (`@buildifier_prebuilt//:buildifier`, a data dependency), else one on PATH, else none.
fn buildifier() -> Option<PathBuf> {
    for path in [
        "buildifier_prebuilt+/buildifier/buildifier.bash",
        "buildifier_prebuilt/buildifier/buildifier.bash",
    ] {
        if let Some(found) = rlocation(path)
            && found.exists()
        {
            return Some(found);
        }
    }
    which("buildifier")
}

/// Python's universal newlines on a text-mode pipe: `\r\n` and `\r` become `\n`.
fn universal_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// `text` as buildifier formats a BUILD file, so the committed file passes `buildifier
/// -mode=check`; as rendered when no buildifier is at hand (the run says so).  Fails only when
/// buildifier cannot be started at all (Python's uncaught `OSError`).
fn formatted(text: &str) -> Result<String, std::io::Error> {
    let Some(buildifier) = buildifier() else {
        println!("warning: no buildifier found; the mirror BUILD is written unformatted");
        return Ok(text.to_string());
    };
    let mut child = Command::new(&buildifier)
        .arg("-type=build")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let input = text.as_bytes().to_vec();
    // `subprocess.run(input=...)` feeds stdin while draining the pipes; a writer thread keeps a
    // large BUILD from blocking either side.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output()?;
    let _ = writer.join();
    let stdout = universal_newlines(&String::from_utf8_lossy(&output.stdout));
    let stderr = universal_newlines(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() || stdout.is_empty() {
        println!(
            "warning: buildifier failed ({}); the mirror BUILD is written unformatted",
            stderr.trim()
        );
        return Ok(text.to_string());
    }
    Ok(stdout)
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

/// The command line of `bazel run //tools/convert:update_index`.
#[derive(Parser, Debug)]
#[command(name = "update_index", about = DESCRIPTION)]
struct Cli {
    /// The checkout whose `tools/convert/index.toml` and mirror package are written; the one
    /// `bazel run` started from by default.
    #[arg(long)]
    workspace: Option<PathBuf>,
}

/// Regenerate tools/convert/index.toml from the ports of the workspace.  `args` are the
/// command line's arguments after the program name; the result is the exit status.
pub fn main(args: &[String]) -> i32 {
    let argv = std::iter::once("update_index".to_string()).chain(args.iter().cloned());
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
    let index = match PortIndex::from_workspace(&workspace) {
        Ok(index) => index,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let target = workspace.join("tools/convert/index.toml");
    if let Err(error) = std::fs::write(&target, index.to_snapshot()) {
        eprintln!("{}: {error}", path_text(&target));
        return 1;
    }
    println!(
        "{}: {} packages, {} targets",
        path_text(&target),
        index.ports.len(),
        index.ports.iter().map(|p| p.targets.len()).sum::<usize>()
    );

    // The package that re-declares each port rule from the lifted text of its BUILD file, as
    // `convert --inline-checks` does for a project, and compares it with the port.
    let ports = match PortSnapshot::from_workspace(&workspace) {
        Ok(ports) => ports,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let build = workspace.join(MIRROR_TEST_PACKAGE).join("BUILD.bazel");
    let package = match mirror_test_package(&ports, COMMAND) {
        Ok(package) => package,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let text = render_package(&package, "", false);
    let text = match formatted(&text) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("buildifier: {error}");
            return 1;
        }
    };
    if let Err(error) = std::fs::write(&build, text) {
        eprintln!("{}: {error}", path_text(&build));
        return 1;
    }
    println!(
        "{}: {} autoconf mirrors, {} other rules",
        path_text(&build),
        package.targets.len(),
        package.after.len() - 1
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_universal_newlines_fold_every_line_ending() {
        assert_eq!(universal_newlines("a\r\nb\rc\n"), "a\nb\nc\n");
        assert_eq!(universal_newlines("plain\n"), "plain\n");
    }

    #[test]
    fn test_path_text_drops_dots_and_repeated_separators() {
        // `str(Path)` spells the separators the platform's way.
        let expected = if cfg!(windows) {
            r"\w\tools\convert\index.toml"
        } else {
            "/w/tools/convert/index.toml"
        };
        assert_eq!(path_text(Path::new("/w/./tools//convert/index.toml")), expected);
        assert_eq!(
            path_text(Path::new("rel/../x")),
            if cfg!(windows) { r"rel\..\x" } else { "rel/../x" }
        );
        assert_eq!(path_text(Path::new("")), ".");
    }

    #[cfg(unix)]
    #[test]
    fn test_which_in_finds_the_first_executable_on_the_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("buildifier"), "#!/bin/sh\n").unwrap(); // not executable
        let found = second.join("buildifier");
        std::fs::write(&found, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&found, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([first.as_path(), second.as_path()]).unwrap();
        assert_eq!(which_in("buildifier", &path), Some(found.clone()));
        assert_eq!(which_in("missing", &path), None);
        // A command with a directory part is checked as it is, PATH aside.
        assert_eq!(which_in(found.to_str().unwrap(), OsStr::new("")), Some(found));
    }
}
