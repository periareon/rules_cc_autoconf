//! Merge new #define / #undef entries from bazel-testlogs into base templates.
//!
//! After running `bazel test //gnulib/tests/compat/...`, the `*_test_gnu_conformance` targets
//! produce expected_config.h.in and expected_subst.h.in from the GNU configure run (see
//! //autoconf/tests/gnu).  This tool merges any NEW symbols from those outputs into the
//! checked-in gnulib/tests/compat/<module>/ templates, preserving existing entries.
//!
//! The port of `update_base_templates.py`.  Usage:
//! `bazel run //gnulib/tools/update_base_templates:update_base_templates_rs -- [--dry-run]
//! [--module NAME] [--workspace DIR]`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use clap::Parser;
use indexmap::IndexMap;
use regex::Regex;
use thiserror::Error;

/// The prefix of the test outputs that are templates: `expected_config.h.in`.
pub const EXPECTED_PREFIX: &str = "expected_";
/// The undeclared outputs directory under a test's log directory.
pub const TEST_OUTPUTS_DIR: &str = "test.outputs";
/// The suffix of the conformance test target of a module.
pub const AUTOCONF_SUFFIX: &str = "_test_gnu_conformance";
/// Where the templates live, relative to the workspace.
pub const COMPAT_REL: &str = "gnulib/tests/compat";

// Patterns for extracting symbol names from template lines.
// config.h.in:  #undef FOO  or  /* #undef FOO */
// subst.h.in:   #define SUBST_FOO "@FOO@"

/// `#undef FOO`.
static UNDEF_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#undef\s+(\w+)").expect("the pattern is valid"));
/// `/* #undef FOO */`.
static COMMENT_UNDEF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/\*\s*#undef\s+(\w+)\s*\*/").expect("the pattern is valid"));
/// `#define FOO value`.
static DEFINE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#define\s+(\w+)\s").expect("the pattern is valid"));

/// The description `--help` shows (argparse's `description`).
const DESCRIPTION: &str =
    "Merge new #define/#undef entries from expected_* test outputs into gnulib/tests/compat/ base templates.";

/// What stops a run: the Python let the exception propagate, the binary prints it and exits 1.
#[derive(Debug, Error)]
pub enum UpdateError {
    /// A file or directory could not be read or written.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The failure.
        source: io::Error,
    },
}

/// Return the symbol name from a #define or #undef line, or None.
pub fn extract_symbol(line: &str) -> Option<&str> {
    for pattern in [&*UNDEF_RE, &*COMMENT_UNDEF_RE, &*DEFINE_RE] {
        if let Some(m) = pattern.captures(line) {
            return m.get(1).map(|group| group.as_str());
        }
    }
    None
}

/// Return {symbol: full_line} for every #define / #undef line in content.
pub fn parse_symbols(content: &str) -> IndexMap<String, String> {
    let mut symbols = IndexMap::new();
    for line in splitlines(content) {
        if let Some(sym) = extract_symbol(line) {
            symbols.insert(sym.to_string(), line.to_string());
        }
    }
    symbols
}

/// Merge new symbols from expected into existing, preserving existing order.
///
/// Returns (merged_content, list_of_added_symbols).
pub fn merge_defines(existing_content: &str, expected_content: &str) -> (String, Vec<String>) {
    let existing_symbols = parse_symbols(existing_content);
    let expected_symbols = parse_symbols(expected_content);

    let new_symbols: IndexMap<&String, &String> = expected_symbols
        .iter()
        .filter(|(sym, _)| !existing_symbols.contains_key(*sym))
        .collect();

    if new_symbols.is_empty() {
        return (existing_content.to_string(), Vec::new());
    }

    let mut lines: Vec<&str> = if existing_content.trim().is_empty() {
        Vec::new()
    } else {
        existing_content.trim_end_matches('\n').split('\n').collect()
    };

    let mut added: Vec<&String> = new_symbols.keys().copied().collect();
    added.sort();
    for sym in &added {
        lines.push(new_symbols[*sym]);
    }

    (format!("{}\n", lines.join("\n")), added.into_iter().cloned().collect())
}

/// Return list of (module, source_path, target_filename) tuples.
pub fn find_expected_files(
    testlogs_compat: &Path,
    module_filter: Option<&str>,
) -> Result<Vec<(String, PathBuf, String)>, UpdateError> {
    let mut results = Vec::new();

    if !testlogs_compat.is_dir() {
        return Ok(results);
    }

    for module_dir in sorted_entries(testlogs_compat)? {
        if !module_dir.is_dir() {
            continue;
        }

        let module = module_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if module_filter.is_some_and(|filter| !filter.is_empty() && module != filter) {
            continue;
        }

        let autoconf_dir = module_dir
            .join(format!("{module}{AUTOCONF_SUFFIX}"))
            .join(TEST_OUTPUTS_DIR);
        if !autoconf_dir.is_dir() {
            continue;
        }

        for expected_file in sorted_entries(&autoconf_dir)? {
            let name = expected_file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(target_name) = name.strip_prefix(EXPECTED_PREFIX) else {
                continue;
            };
            results.push((module.clone(), expected_file.clone(), target_name.to_string()));
        }
    }

    Ok(results)
}

/// `sorted(path.iterdir())`.
fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>, UpdateError> {
    let entries = std::fs::read_dir(dir).map_err(|source| UpdateError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| UpdateError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        paths.push(entry.path());
    }
    paths.sort();
    Ok(paths)
}

/// `str.splitlines()`: the line boundaries are more than `\n`.
fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        out.push(&text[start..index]);
        let mut next = index + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|&(_, n)| n == '\n') {
            chars.next();
            next += 1;
        }
        start = next;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `Path.read_text()`: text mode with universal newlines, `\r\n` and a lone `\r` read as `\n`.
fn read_text(path: &Path) -> Result<String, UpdateError> {
    let bytes = std::fs::read(path).map_err(|source| UpdateError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

/// `Path.write_text()`.
fn write_text(path: &Path, text: &str) -> Result<(), UpdateError> {
    std::fs::write(path, text).map_err(|source| UpdateError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// The command line.
#[derive(Debug, Parser)]
#[command(name = "update_base_templates", about = DESCRIPTION, long_about = DESCRIPTION)]
struct Cli {
    /// `--dry-run`.
    #[arg(long, help = "Print what would change without modifying files.")]
    dry_run: bool,
    /// `--workspace`.  The Python detects the default from its own location; the binary takes
    /// the checkout `bazel run` was started from (`BUILD_WORKSPACE_DIRECTORY`), else the
    /// working directory.
    #[arg(long, help = "Workspace root (default: auto-detected from script location).")]
    workspace: Option<PathBuf>,
    /// `--module`.
    #[arg(long, help = "Update only a specific module (e.g. 'stdlib_h').")]
    module: Option<String>,
}

/// The run; the exit status (`sys.exit(1)` for the early exits).
fn run(cli: &Cli) -> Result<i32, UpdateError> {
    let workspace: PathBuf = match &cli.workspace {
        Some(workspace) => workspace.clone(),
        None => match std::env::var_os("BUILD_WORKSPACE_DIRECTORY").filter(|root| !root.is_empty()) {
            Some(root) => PathBuf::from(root),
            None => PathBuf::from("."),
        },
    };
    let testlogs = workspace.join("bazel-testlogs");

    if !testlogs.exists() {
        eprintln!("ERROR: bazel-testlogs not found. Run tests first:\n  bazel test //gnulib/tests/compat/...");
        return Ok(1);
    }

    let testlogs_compat = testlogs.join(COMPAT_REL);
    if !testlogs_compat.is_dir() {
        eprintln!("ERROR: No gnulib compat test outputs found in bazel-testlogs.");
        return Ok(1);
    }

    let entries = find_expected_files(&testlogs_compat, cli.module.as_deref())?;
    if entries.is_empty() {
        match cli.module.as_deref().filter(|module| !module.is_empty()) {
            Some(module) => eprintln!("No expected_* files found for module '{module}'."),
            None => eprintln!("No expected_* files found in bazel-testlogs."),
        }
        return Ok(1);
    }

    let mut merged_count = 0;
    let mut skipped_missing = 0;
    let mut skipped_identical = 0;
    let mut total_added = 0;

    for (module, source, target_name) in &entries {
        let target_dir = workspace.join(COMPAT_REL).join(module);
        let target = target_dir.join(target_name);
        let shown = Path::new(COMPAT_REL).join(module).join(target_name);

        if !target_dir.is_dir() {
            skipped_missing += 1;
            continue;
        }

        let expected_content = read_text(source)?;

        if !target.exists() {
            if cli.dry_run {
                let syms = parse_symbols(&expected_content);
                println!("  [dry-run] Would create: {} ({} symbols)", shown.display(), syms.len());
            } else {
                write_text(&target, &expected_content)?;
                println!("  CREATE: {}", shown.display());
            }
            merged_count += 1;
            continue;
        }

        let existing_content = read_text(&target)?;
        let (merged, added) = merge_defines(&existing_content, &expected_content);

        if added.is_empty() {
            skipped_identical += 1;
            continue;
        }

        total_added += added.len();
        if cli.dry_run {
            println!(
                "  [dry-run] Would add {} symbol(s) to {}:",
                added.len(),
                shown.display()
            );
            for sym in &added {
                println!("    + {sym}");
            }
        } else {
            write_text(&target, &merged)?;
            println!("  MERGE: {} (+{}: {})", shown.display(), added.len(), added.join(", "));
        }
        merged_count += 1;
    }

    eprintln!(
        "\nSummary: {merged_count} {}merged (+{total_added} symbols), {skipped_identical} identical, \
         {skipped_missing} missing target dir.",
        if cli.dry_run { "would be " } else { "" }
    );
    Ok(0)
}

fn main() {
    // NOTE(port): clap's usage and help text, not argparse's; the exit status matches (0 for
    // --help, 2 for a bad command line).
    let cli = Cli::parse();
    let status = match run(&cli) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    };
    std::process::exit(status);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn extract_symbol_cases() {
        assert_eq!(extract_symbol("#undef FOO"), Some("FOO"));
        assert_eq!(extract_symbol("#undef\tFOO_BAR  "), Some("FOO_BAR"));
        assert_eq!(extract_symbol("/* #undef HAVE_X */"), Some("HAVE_X"));
        assert_eq!(extract_symbol("/*#undef HAVE_Y*/"), Some("HAVE_Y"));
        assert_eq!(extract_symbol("#define SUBST_FOO \"@FOO@\""), Some("SUBST_FOO"));
        assert_eq!(extract_symbol("#define FOO"), None);
        assert_eq!(extract_symbol("#define FOO\t1"), Some("FOO"));
        assert_eq!(extract_symbol(" #undef FOO"), None);
        assert_eq!(extract_symbol("#undefined FOO"), None);
        assert_eq!(extract_symbol("/* comment */"), None);
        assert_eq!(extract_symbol(""), None);
        assert_eq!(extract_symbol("#define Fö_1 2"), Some("Fö_1"));
        assert_eq!(extract_symbol("/* #undef A */ trailing"), Some("A"));
    }

    #[test]
    fn parse_symbols_keeps_first_seen_order_and_last_line() {
        let content =
            "/* config.h.in */\n#undef B\n#undef A\n/* #undef C */\n#define SUBST_D \"@D@\"\n#undef A\r\nnot a line\n";
        assert_eq!(
            parse_symbols(content),
            map(&[
                ("B", "#undef B"),
                ("A", "#undef A"),
                ("C", "/* #undef C */"),
                ("SUBST_D", "#define SUBST_D \"@D@\""),
            ])
        );
        assert!(parse_symbols("").is_empty());
    }

    #[test]
    fn merge_defines_appends_new_symbols_sorted() {
        assert_eq!(
            merge_defines(
                "/* config.h.in */\n#undef B\n#undef A\n",
                "#undef A\n#undef Z\n#undef C\n#undef B\n"
            ),
            (
                "/* config.h.in */\n#undef B\n#undef A\n#undef C\n#undef Z\n".to_string(),
                strings(&["C", "Z"])
            )
        );
        assert_eq!(
            merge_defines("x\n", "#undef b\n#undef B\n#undef _a\n#undef a\n"),
            (
                "x\n#undef B\n#undef _a\n#undef a\n#undef b\n".to_string(),
                strings(&["B", "_a", "a", "b"])
            )
        );
    }

    #[test]
    fn merge_defines_nothing_new_returns_existing_unchanged() {
        assert_eq!(
            merge_defines("/* config.h.in */\n#undef B\n#undef A\n", "#undef A\n#undef B\n"),
            ("/* config.h.in */\n#undef B\n#undef A\n".to_string(), Vec::new())
        );
        assert_eq!(merge_defines("#undef B\n", ""), ("#undef B\n".to_string(), Vec::new()));
    }

    #[test]
    fn merge_defines_edges() {
        assert_eq!(
            merge_defines("", "#undef A\n#undef B\n"),
            ("#undef A\n#undef B\n".to_string(), strings(&["A", "B"]))
        );
        assert_eq!(
            merge_defines("\n\n  \n", "#undef A\n"),
            ("#undef A\n".to_string(), strings(&["A"]))
        );
        assert_eq!(
            merge_defines("#undef B\n\n\n", "#undef A\n"),
            ("#undef B\n#undef A\n".to_string(), strings(&["A"]))
        );
        assert_eq!(
            merge_defines("#undef B", "/* #undef A */\n"),
            ("#undef B\n/* #undef A */\n".to_string(), strings(&["A"]))
        );
    }

    #[test]
    fn find_expected_files_on_a_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (module, files) in [
            (
                "stdlib_h",
                Some(vec!["expected_config.h.in", "expected_subst.h.in", "fingerprint.json"]),
            ),
            ("alpha", Some(vec!["expected_config.h.in"])),
            ("nooutputs", None),
            ("zeta", Some(vec!["expected_zzz", "expected_"])),
        ] {
            let Some(files) = files else {
                std::fs::create_dir(root.join(module)).unwrap();
                continue;
            };
            let outputs = root
                .join(module)
                .join(format!("{module}{AUTOCONF_SUFFIX}"))
                .join(TEST_OUTPUTS_DIR);
            std::fs::create_dir_all(&outputs).unwrap();
            for file in files {
                std::fs::write(outputs.join(file), "x").unwrap();
            }
        }
        std::fs::write(root.join("afile"), "").unwrap();
        std::fs::create_dir_all(root.join("wrongname/other_test_gnu_conformance/test.outputs")).unwrap();

        let relative = |found: Vec<(String, PathBuf, String)>| -> Vec<(String, String, String)> {
            found
                .into_iter()
                .map(|(module, path, target)| {
                    (
                        module,
                        path.strip_prefix(root).unwrap().to_string_lossy().into_owned(),
                        target,
                    )
                })
                .collect()
        };
        let triple = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        assert_eq!(
            relative(find_expected_files(root, None).unwrap()),
            vec![
                triple(
                    "alpha",
                    "alpha/alpha_test_gnu_conformance/test.outputs/expected_config.h.in",
                    "config.h.in"
                ),
                triple(
                    "stdlib_h",
                    "stdlib_h/stdlib_h_test_gnu_conformance/test.outputs/expected_config.h.in",
                    "config.h.in"
                ),
                triple(
                    "stdlib_h",
                    "stdlib_h/stdlib_h_test_gnu_conformance/test.outputs/expected_subst.h.in",
                    "subst.h.in"
                ),
                triple("zeta", "zeta/zeta_test_gnu_conformance/test.outputs/expected_", ""),
                triple(
                    "zeta",
                    "zeta/zeta_test_gnu_conformance/test.outputs/expected_zzz",
                    "zzz"
                ),
            ]
        );
        assert_eq!(
            relative(find_expected_files(root, Some("alpha")).unwrap()),
            vec![triple(
                "alpha",
                "alpha/alpha_test_gnu_conformance/test.outputs/expected_config.h.in",
                "config.h.in"
            )]
        );
        assert!(find_expected_files(root, Some("nope")).unwrap().is_empty());
        assert!(find_expected_files(&root.join("missing"), None).unwrap().is_empty());
        assert!(find_expected_files(&root.join("afile"), None).unwrap().is_empty());
    }

    #[test]
    fn read_text_translates_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"#undef A\r\n#undef B\rx\n").unwrap();
        assert_eq!(read_text(&path).unwrap(), "#undef A\n#undef B\nx\n");
    }
}
