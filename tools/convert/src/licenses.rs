//! The SPDX identifier of a license file a release ships, read from its text.
//!
//! A `COPYING` or `LICENSE` is the license text, not the project's licensing statement: the GPL
//! family's text is the same for a project that is `GPL-3.0-only` and one that is
//! `GPL-3.0-or-later`, and the clause that decides it ("or (at your option) any later version")
//! lives in the source headers.  So the text gives the family and version, the source headers the
//! suffix, and anything the fingerprints do not know (a custom notice, a dual license written out
//! by hand, Creative Commons) is left to a `license:` decision.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

// An anchor in the normalized text (lowercase, one space between words) and the SPDX family it
// names; the one found earliest in the text is the title's.
const GNU_FAMILIES: [(&str, &str); 4] = [
    ("gnu affero general public license", "AGPL"),
    ("gnu lesser general public license", "LGPL"),
    ("gnu library general public license", "LGPL"),
    ("gnu general public license", "GPL"),
];
const VERSIONED: [(&str, &str); 3] = [
    ("gnu free documentation license", "GFDL"),
    ("apache license", "Apache"),
    ("mozilla public license", "MPL"),
];
const PERMISSIVE: [(&str, &str); 3] = [
    ("permission is hereby granted, free of charge", "MIT"),
    (
        "permission to use, copy, modify, and/or distribute this software for any purpose with or without fee",
        "ISC",
    ),
    (
        "permission to use, copy, modify, and distribute this software for any purpose with or without fee",
        "ISC",
    ),
];
const BSD_ANCHOR: &str = "redistribution and use in source and binary forms";
static VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"version (\d+(?:\.\d+)?)").expect("the version pattern is valid"));
const HEADER_SUFFIXES: [&str; 12] = [
    ".c", ".h", ".cc", ".cpp", ".hh", ".y", ".l", ".m4", ".ac", ".am", ".sh", ".py",
];
const HEADER_LINES: usize = 40;
const HEADER_FILES: usize = 400;
const SKIP_DIRS: [&str; 7] = [".git", "build-aux", "m4", "po", "doc", "tests", "test"];
/// The number of characters of the license text read, Python's `[:8000]`.
const TEXT_CHARS: usize = 8000;

/// Python's `str.isspace`: Unicode white space plus the ASCII separators U+001C..U+001F.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn normalized(text: &str) -> String {
    text.to_lowercase()
        .split(py_isspace)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `3` -> `3.0`, `2.1` -> `2.1`: how SPDX writes the GNU and Apache versions.
fn spdx_version(version: &str) -> String {
    if version.contains('.') {
        version.to_string()
    } else {
        format!("{version}.0")
    }
}

/// The SPDX identifier of `src/file` and the evidence in one line; None with the reason when
/// the text is not one the fingerprints know, or a GNU license whose `-only` / `-or-later`
/// suffix the source headers do not settle.  The error is Python's `OSError` reading the file.
pub fn detect(src: &Path, file: &str) -> io::Result<(Option<String>, String)> {
    let raw = fs::read(src.join(file))?;
    let text = normalized(
        &String::from_utf8_lossy(&raw)
            .chars()
            .take(TEXT_CHARS)
            .collect::<String>(),
    );
    // The title comes first; the GPL's preamble mentions the Library GPL further down, so the
    // family is the earliest anchor, not the first in the table.
    let found = GNU_FAMILIES
        .iter()
        .filter_map(|(anchor, family)| text.find(anchor).map(|at| (at, *family)))
        .min();
    if let Some((at, family)) = found {
        let Some(m) = VERSION_RE.captures_at(&text, at) else {
            return Ok((None, format!("{file} is a {family} text without a version line")));
        };
        let version = spdx_version(&m[1]);
        let (suffix, evidence) = gnu_suffix(src, &version);
        return Ok(match suffix {
            None => (None, format!("{file} is the {family} {version} text, but {evidence}")),
            Some(suffix) => (
                Some(format!("{family}-{version}{suffix}")),
                format!("{file} is the {family} {version} text and {evidence}"),
            ),
        });
    }
    for (anchor, family) in VERSIONED {
        if let Some(at) = text.find(anchor) {
            let Some(m) = VERSION_RE.captures_at(&text, at) else {
                return Ok((None, format!("{file} is a {family} text without a version line")));
            };
            let version = spdx_version(&m[1]);
            return Ok((
                Some(format!("{family}-{version}")),
                format!("{file} is the {family} {version} text"),
            ));
        }
    }
    for (anchor, family) in PERMISSIVE {
        if text.contains(anchor) {
            return Ok((Some(family.to_string()), format!("{file} is the {family} text")));
        }
    }
    if text.contains(BSD_ANCHOR) {
        // The third clause is the non-endorsement one, spelled "neither the name" or, in the
        // BSD-derived projects' own texts (libpcap), "the names of the authors may not be used".
        let clauses = if text.contains("advertising materials") {
            4
        } else if text.contains("neither the name") || text.contains("may not be used to endorse") {
            3
        } else {
            2
        };
        return Ok((
            Some(format!("BSD-{clauses}-Clause")),
            format!("{file} is a {clauses}-clause BSD text"),
        ));
    }
    Ok((None, format!("{file} is not a license text the converter recognizes")))
}

/// The first `count` lines of `text` as Python's `readline` in universal-newlines mode returns
/// them: `\r\n` and a lone `\r` end a line like `\n` does.
fn head_lines(text: &str, count: usize) -> String {
    let mut out = String::new();
    let mut lines = 0;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                out.push('\n');
                lines += 1;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
                lines += 1;
            }
            _ => out.push(c),
        }
        if lines >= count {
            break;
        }
    }
    out
}

/// `-or-later` or `-only`, from the source headers: "or (at your option) any later version"
/// against a bare "version N of the License".  None when no header says, or they disagree.
fn gnu_suffix(src: &Path, version: &str) -> (Option<&'static str>, String) {
    let mut later = 0;
    let mut only = 0;
    let bare = version.strip_suffix(".0").unwrap_or(version);
    let only_re = Regex::new(&format!(
        r"version {}(?:\.0)? of the (?:gnu )?[a-z ]*general public license",
        regex::escape(bare)
    ))
    .expect("an escaped version number makes a valid pattern");
    for path in source_files(src) {
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        let head = normalized(&head_lines(&String::from_utf8_lossy(&raw), HEADER_LINES));
        if head.contains("any later version") {
            later += 1;
        } else if only_re.is_match(&head) {
            only += 1;
        }
    }
    if later > 0 && only == 0 {
        return (
            Some("-or-later"),
            format!("{later} source headers accept any later version"),
        );
    }
    if only > 0 && later == 0 {
        return (Some("-only"), format!("{only} source headers name that version alone"));
    }
    if later > 0 && only > 0 {
        return (
            None,
            format!("the source headers disagree ({later} accept a later version, {only} do not)"),
        );
    }
    (
        None,
        "no source header says whether a later version is accepted".to_string(),
    )
}

/// Every path under `root`, as `Path.rglob("*")` yields them: files, directories and symlinks
/// at any depth, symlinked directories not entered, unreadable directories passed over.
fn walk(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        out.push(path.clone());
        if is_dir {
            walk(&path, out);
        }
    }
}

/// Up to `HEADER_FILES` sources under `src`, the build and test directories left out.
fn source_files(src: &Path) -> Vec<PathBuf> {
    let skip: BTreeSet<&str> = SKIP_DIRS.into_iter().collect();
    let mut all = Vec::new();
    walk(src, &mut all);
    all.sort();
    let mut out: Vec<PathBuf> = Vec::new();
    for path in all {
        if out.len() >= HEADER_FILES {
            break;
        }
        let suffix = path.extension().map(|ext| format!(".{}", ext.to_string_lossy()));
        let is_source = suffix.is_some_and(|suffix| HEADER_SUFFIXES.contains(&suffix.as_str()));
        let in_skipped = path.strip_prefix(src).is_ok_and(|rel| {
            let parts: Vec<_> = rel.components().collect();
            parts[..parts.len().saturating_sub(1)]
                .iter()
                .any(|part| skip.contains(part.as_os_str().to_string_lossy().as_ref()))
        });
        if path.is_file() && is_source && !in_skipped {
            out.push(path);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GPL3: &str = "GNU GENERAL PUBLIC LICENSE\n   Version 3, 29 June 2007\n\n Copyright (C) 2007 Free Software Foundation, Inc.\n";
    const LGPL21: &str = "GNU LESSER GENERAL PUBLIC LICENSE\n   Version 2.1, February 1999\n";
    const OR_LATER: &str = "/* This program is free software: you can redistribute it and/or modify\n   it under the terms of the GNU General Public License as published by\n   the Free Software Foundation, either version 3 of the License, or\n   (at your option) any later version. */\n";
    const ONLY: &str = "/* Licensed under the terms of version 2.1 of the GNU Lesser General Public License. */\n";

    fn tree(root: &Path, license_text: &str, headers: &[&str], name: &str) {
        fs::write(root.join(name), license_text).unwrap();
        for (i, header) in headers.iter().enumerate() {
            fs::write(root.join(format!("src{i}.c")), format!("{header}int x;\n")).unwrap();
        }
    }

    /// The text gives family and version; the headers' "any later version" gives `-or-later`, a
    /// bare "version N of the License" `-only`.
    #[test]
    fn test_gnu_text_with_the_headers_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        tree(tmp.path(), GPL3, &[OR_LATER, OR_LATER], "COPYING");
        let (spdx, evidence) = detect(tmp.path(), "COPYING").unwrap();
        assert_eq!(spdx.as_deref(), Some("GPL-3.0-or-later"));
        assert!(
            evidence.contains("2 source headers accept any later version"),
            "{evidence}"
        );
        let only = tmp.path().join("only");
        fs::create_dir(&only).unwrap();
        tree(&only, LGPL21, &[ONLY], "COPYING.LESSER");
        assert_eq!(
            detect(&only, "COPYING.LESSER").unwrap().0.as_deref(),
            Some("LGPL-2.1-only")
        );
    }

    /// A GNU text whose suffix the headers leave open is not guessed: the caller asks.
    #[test]
    fn test_gnu_text_the_headers_do_not_settle() {
        let cases: [(&[&str], &str); 2] = [
            (&[], "no source header says"),
            (
                &[OR_LATER, "/* under version 3 of the GNU General Public License */\n"],
                "disagree",
            ),
        ];
        for (headers, reason) in cases {
            let tmp = tempfile::tempdir().unwrap();
            tree(tmp.path(), GPL3, headers, "COPYING");
            let (spdx, evidence) = detect(tmp.path(), "COPYING").unwrap();
            assert_eq!(spdx, None);
            assert!(evidence.contains(reason), "{evidence}");
        }
    }

    /// The permissive licenses are recognized from their text alone.
    #[test]
    fn test_permissive_texts() {
        let cases = [
            (
                "Permission is hereby granted, free of charge, to any person obtaining a copy\n",
                "MIT",
            ),
            (
                "Redistribution and use in source and binary forms, with or without modification, are permitted \
                 provided that the following conditions are met:\n1. ...\n2. ...\n3. Neither the name of the \
                 author nor the names of its contributors may be used\n",
                "BSD-3-Clause",
            ),
            (
                "Redistribution and use in source and binary forms, with or without modification, are permitted\n",
                "BSD-2-Clause",
            ),
            ("Apache License\nVersion 2.0, January 2004\n", "Apache-2.0"),
            ("Mozilla Public License Version 2.0\n", "MPL-2.0"),
            (
                "Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee\n",
                "ISC",
            ),
        ];
        for (text, spdx) in cases {
            let tmp = tempfile::tempdir().unwrap();
            fs::write(tmp.path().join("LICENSE"), text).unwrap();
            assert_eq!(
                detect(tmp.path(), "LICENSE").unwrap().0.as_deref(),
                Some(spdx),
                "{text}"
            );
        }
    }

    /// The GPL 2 text mentions the Library GPL in its preamble: the family is the title's.
    #[test]
    fn test_title_before_preamble_mentions() {
        let gpl2 = "GNU GENERAL PUBLIC LICENSE\n Version 2, June 1991\n\n Preamble\n ... use the GNU Library General \
                    Public License instead of this License.\n";
        let tmp = tempfile::tempdir().unwrap();
        tree(tmp.path(), gpl2, &[OR_LATER], "LICENSE.GPL-2");
        assert_eq!(
            detect(tmp.path(), "LICENSE.GPL-2").unwrap().0.as_deref(),
            Some("GPL-2.0-or-later")
        );
    }

    /// libpcap's text spells the non-endorsement clause as "the names of the authors may not be
    /// used": three clauses, like the standard "neither the name" wording.
    #[test]
    fn test_bsd_third_clause_spellings() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("LICENSE"),
            "Redistribution and use in source and binary forms, with or without modification, are permitted \
             provided that the following conditions are met: 1. ... 2. ... 3. The names of the authors may not \
             be used to endorse or promote products derived from this software\n",
        )
        .unwrap();
        assert_eq!(
            detect(tmp.path(), "LICENSE").unwrap().0.as_deref(),
            Some("BSD-3-Clause")
        );
    }

    #[test]
    fn test_unknown_text() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("COPYRIGHT"),
            "Copyright 2001 Example Corp. All rights reserved. See the website.\n",
        )
        .unwrap();
        let (spdx, evidence) = detect(tmp.path(), "COPYRIGHT").unwrap();
        assert_eq!(spdx, None);
        assert!(
            evidence.contains("not a license text the converter recognizes"),
            "{evidence}"
        );
    }

    /// Sources are visited in `rglob` order, component-wise, with the skipped directories and
    /// the cap on the count honoured.
    #[test]
    fn source_files_follow_rglob_order_and_skips() {
        let tmp = tempfile::tempdir().unwrap();
        for rel in [
            "a-b.c",
            "a/b.c",
            "tests/x.c",
            "lib/m4/y.c",
            "lib/z.h",
            "lib/z.txt",
            ".hidden.c",
        ] {
            let path = tmp.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "").unwrap();
        }
        let got: Vec<String> = source_files(tmp.path())
            .iter()
            .map(|p| p.strip_prefix(tmp.path()).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(got, [".hidden.c", "a/b.c", "a-b.c", "lib/z.h"]);
    }
}
