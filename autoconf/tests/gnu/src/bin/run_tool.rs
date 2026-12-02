//! `bazel run` entry point for the bundled autotools (e.g. `:autoconf -- --version`).

use std::env;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use autotools::Autotools;

/// Run `AUTOTOOLS_TOOL` with the command line arguments in the caller's working directory and
/// return its exit code.
fn run() -> Result<i32, String> {
    let tool = env::var("AUTOTOOLS_TOOL").map_err(|_| "AUTOTOOLS_TOOL is not set in the environment".to_string())?;
    let tmp = tempfile::Builder::new()
        .prefix("autotools-")
        .tempdir()
        .map_err(|e| format!("Failed to create a temporary directory: {e}"))?;
    let autotools = Autotools::new(tmp.path(), None).map_err(|e| e.to_string())?;
    let args: Vec<String> = env::args().skip(1).collect();
    let (argv, env) = autotools.invocation(&tool, &args, None).map_err(|e| e.to_string())?;
    let cwd = env::var_os("BUILD_WORKING_DIRECTORY")
        .map(PathBuf::from)
        .or_else(|| env::current_dir().ok())
        .ok_or_else(|| "Failed to determine the working directory".to_string())?;
    let status = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(&cwd)
        .env_clear()
        .envs(&env)
        .status()
        .map_err(|e| format!("{}: {e}", argv[0]))?;
    // `subprocess.call` reports a signal as the negated signal number; `sys.exit` of that is
    // the low byte, which `exit()` produces too.
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        status.code().or_else(|| status.signal().map(|s| -s)).unwrap_or(1)
    };
    #[cfg(not(unix))]
    let code = status.code().unwrap_or(1);
    Ok(code)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from((code & 0xff) as u8),
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
