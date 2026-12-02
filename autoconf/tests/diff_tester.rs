//! The `diff_test` runner.
//!
//! Reads `TEST_FILE_1` and `TEST_FILE_2` (rlocationpaths, as `diff_test.bzl` sets them), prints
//! their unified diff in unittest's framing and exits non-zero when they differ.  Both sides and
//! the diff are left in `TEST_UNDECLARED_OUTPUTS_DIR` for a reviewer.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use autotools::diff::diff;
use autotools::{rlocation, splitlines, universal_newlines};

/// The runfile `rloc`, as the Python's `Rlocation` plus existence check.
fn locate(rloc: &str) -> Result<PathBuf, String> {
    rlocation(rloc)
        .filter(|p| p.exists())
        .ok_or_else(|| format!("Failed to locate runfile: {rloc}"))
}

/// `Path.read_text(encoding="utf-8")`: strict UTF-8 with universal newlines.
fn read_text(path: &Path) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(universal_newlines(&text))
}

/// `Path.name`.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The `test_diff` case: Ok(None) when the files match, Ok(Some(message)) when they differ.
fn test_diff() -> Result<Option<String>, String> {
    let file_1_rloc = env::var("TEST_FILE_1").map_err(|_| "TEST_FILE_1 is not set in the environment".to_string())?;
    let file_2_rloc = env::var("TEST_FILE_2").map_err(|_| "TEST_FILE_2 is not set in the environment".to_string())?;
    let file_1 = locate(&file_1_rloc)?;
    let file_2 = locate(&file_2_rloc)?;

    let text_1 = read_text(&file_1)?;
    let text_2 = read_text(&file_2)?;
    let diff_output = diff(
        &splitlines(&text_1),
        &splitlines(&text_2),
        Some(&file_1_rloc),
        Some(&file_2_rloc),
    );

    // Leave both sides and the diff where a reviewer can find them.
    if let Some(outputs_dir) = env::var_os("TEST_UNDECLARED_OUTPUTS_DIR") {
        let outputs_dir = PathBuf::from(outputs_dir);
        let expected = outputs_dir.join("expected");
        let actual = outputs_dir.join("actual");
        for (dir, file) in [(&expected, &file_1), (&actual, &file_2)] {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let copy = dir.join(file_name(file));
            fs::copy(file, &copy).map_err(|e| format!("{}: {e}", copy.display()))?;
        }
        if !diff_output.is_empty() {
            let patch = outputs_dir.join("diff.patch");
            fs::write(&patch, format!("{diff_output}\n")).map_err(|e| format!("{}: {e}", patch.display()))?;
        }
    }

    if diff_output.is_empty() {
        return Ok(None);
    }
    let divider = "=".repeat(70);
    Ok(Some(format!("Files differ\n{divider}\n```diff\n{diff_output}\n```")))
}

fn main() -> ExitCode {
    let divider = "-".repeat(70);
    let banner = "=".repeat(70);
    match test_diff() {
        Ok(None) => {
            eprintln!(".\n{divider}\nRan 1 test\n\nOK");
            ExitCode::SUCCESS
        }
        Ok(Some(message)) => {
            eprintln!(
                "F\n{banner}\nFAIL: test_diff (__main__.DiffTests.test_diff)\nCompare two files.\n{divider}\n\
                 AssertionError: {message}\n\n{divider}\nRan 1 test\n\nFAILED (failures=1)"
            );
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!(
                "E\n{banner}\nERROR: test_diff (__main__.DiffTests.test_diff)\n{divider}\n{error}\n\n{divider}\n\
                 Ran 1 test\n\nFAILED (errors=1)"
            );
            ExitCode::FAILURE
        }
    }
}
