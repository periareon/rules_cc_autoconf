//! The automake tree: finding the Makefile.am files, parsing their libraries and programs
//! (automake's and hand-written Makefile.in's), and make-variable expansion.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::{Captures, Regex};

use crate::common::{LIBRARY_RE, SOURCE_SUFFIXES, makefile_relative};
use crate::dataflow as df;
use crate::decisions as dec;
use crate::gnulibmk;
use crate::install_dirs::INSTALL_DIRS;
use crate::ir::{AttrValue, CheckItem, Package, Statement, Target};
use crate::lower;
use crate::translate::ProjectState;

/// A file's text as Python's `read_text(encoding="utf-8", errors="replace")` returns it: invalid
/// UTF-8 replaced, and the universal-newline translation of `\r\n` and `\r` to `\n`.
fn read_text(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

/// `path.name`: the last component of a path as text ("" when it has none).
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `word.rsplit("/", 1)[-1]`: the text after the last slash.
fn basename(word: &str) -> &str {
    match word.rfind('/') {
        Some(at) => &word[at + 1..],
        None => word,
    }
}

/// `{"<file>:<lines>": [...]}`: the `if COND ... endif` block of an automake file, as the
/// excerpt of a decision request's context.
pub fn am_block(text: &str, name: &str, conditional: &str) -> IndexMap<String, dec::ContextValue> {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let wanted = format!("if {conditional}");
    for (start, line) in lines.iter().enumerate().map(|(i, line)| (i + 1, line)) {
        if line.trim() != wanted {
            continue;
        }
        let mut depth: i64 = 0;
        for end in start..=lines.len() {
            let word = lines[end - 1].trim().split(' ').next().unwrap_or("");
            if word == "if" {
                depth += 1;
            } else if word == "endif" {
                depth -= 1;
                if depth == 0 {
                    let block: Vec<dec::ContextValue> = lines[start - 1..end]
                        .iter()
                        .map(|l| dec::ContextValue::Str(l.trim_end().to_string()))
                        .collect();
                    return IndexMap::from([(format!("{name}:{start}-{end}"), dec::ContextValue::List(block))]);
                }
            }
        }
        break;
    }
    IndexMap::new()
}

/// Directories whose Makefile.am builds nothing a consumer links or runs.
const SKIP_SUBDIRS: [&str; 10] = [
    "po",
    "doc",
    "man",
    "tests",
    "gnulib-tests",
    "testsuite",
    "test",
    "m4",
    "build-aux",
    "gnulib",
];

static COMPUTED_SUBDIRS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(?:DIST_)?SUBDIRS\s*\+?=.*\$\(").expect("a valid pattern"));

/// Sub-configures a project names only at configure time.
///
/// texlive's `libs/Makefile.am` says `SUBDIRS = . $(MAKE_SUBDIRS)` and configure fills the
/// variable from a list in its own m4; `AC_CONFIG_SUBDIRS` never sees literal names.  When a
/// Makefile.am's SUBDIRS is computed like that, the immediate child directories that carry
/// a configure.ac of their own are those sub-configures.
pub fn configured_subdirs(src: &Path, known: &IndexSet<String>) -> io::Result<Vec<String>> {
    let makefile = src.join("Makefile.am");
    if !makefile.is_file() || !COMPUTED_SUBDIRS_RE.is_match(&read_text(&makefile)?) {
        return Ok(Vec::new());
    }
    let mut children: Vec<(String, PathBuf)> = fs::read_dir(src)?
        .map(|entry| entry.map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())))
        .collect::<io::Result<_>>()?;
    children.sort();
    let mut found = Vec::new();
    for (name, child) in children {
        if child.is_dir()
            && !known.contains(&name)
            && !SKIP_SUBDIRS.contains(&name.as_str())
            && ["configure.ac", "configure.in"].iter().any(|c| child.join(c).is_file())
        {
            found.push(name);
        }
    }
    Ok(found)
}

const OBJECT_SUFFIXES: [&str; 3] = [".o", ".lo", ".obj"];
/// The values of a substitution that is an object suffix (`foo.@O@`), dot left out.
const OBJECT_SUFFIX_VALUES: [&str; 3] = ["o", "lo", "obj"];
/// The values of a substitution that is an archive suffix (`libfoo.@A@`), dot left out.
const ARCHIVE_SUFFIX_VALUES: [&str; 2] = ["a", "la"];
// `$(CC) ... -o $@`, `-o $(PROG)`, or `-o tftp$(X)`: a link line (a compile line's target carries a suffix).
static LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$[({](?:CC|CXX|LINK|CCLD|CXXLD|LIBTOOL)[)}].*\s-o\s*\S").expect("a valid pattern"));
// A link command whose output is the rule's target.
static LINKS_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s-o\s*\$@(?:\s|$)").expect("a valid pattern"));
// An install command in a recipe: `$(INSTALL_DATA) libreadline.a $(DESTDIR)$(libdir)/...`,
// `$(INSTALL_PROGRAM) tcpdump ...`, a project's own `${INSTALL_LIBRARY} libirs.a ...` (BIND),
// a bare `install -m 644 ...`.
static INSTALL_CMD_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"\$[({]INSTALL(?:_[A-Z0-9_]+)?[)}]|(?<![\w./-])install\s+-").expect("a valid pattern")
});
static SUBST_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@([A-Za-z_][A-Za-z0-9_]*)@").expect("a valid pattern"));

// Python's `re.match` with `$`: a trailing newline is allowed (`\n?\z`).
static COMPILER_OVERRIDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\$[({]([A-Za-z_][A-Za-z0-9_]*)[)}]\n?\z").expect("a valid pattern"));

/// The variable a Makefile.am sets `CC` (or `CXX`) to when it is not the configured host
/// compiler: grub's `grub-core/Makefile.am` begins with `CC=$(TARGET_CC)`, and everything it
/// builds (the kernel, the modules) is firmware code for another toolchain.
fn other_compiler(mk: &gnulibmk::Makefile) -> Option<String> {
    for var in ["CC", "CXX"] {
        let words = mk.variables.get(var).map(Vec::as_slice).unwrap_or(&[]);
        let found = match words {
            [word] => COMPILER_OVERRIDE_RE.captures(word),
            _ => None,
        };
        if let Some(m) = found
            && ![var, "CC", "CXX"].contains(&&m[1])
        {
            return Some(m[1].to_string());
        }
    }
    None
}

/// Parse one Makefile of the tree; a hand-written Makefile.in (an autoconf project
/// without automake) gets its programs and libraries from its rules.  A Makefile that
/// switches to another compiler builds nothing for the host: its programs and libraries
/// are left out and reported, for the hand-written BUILD.bazel to cover with rules of its own.
pub fn parse_tree_makefile(
    directory: &str,
    makefile: &Path,
    text: &str,
    src: Option<&Path>,
    state: Option<&mut ProjectState>,
    mut notes: Option<&mut Vec<String>>,
) -> gnulibmk::Makefile {
    let hand_written = ["Makefile.in", "Makefile"].contains(&file_name(makefile).as_str());
    let inlined = match (src, state.as_deref()) {
        (Some(src), Some(state)) if hand_written => {
            // A line that is one substitution is make text config.status writes: a file's
            // (AC_SUBST_FILE), or a literal's (BIND's `@BIND9_CO_RULE@`, the header `.c.o:` of
            // the compile rule whose recipe follows).
            let with_files = with_subst_files(text, src, &state.subst_files, 0);
            let substs = settled_substs(state);
            SUBST_FILE_LINE_RE
                .replace_all(&with_files, |m: &Captures| {
                    substs.get(&m[1]).cloned().unwrap_or_else(|| m[0].to_string())
                })
                .into_owned()
        }
        _ => text.to_string(),
    };
    let mut mk = gnulibmk::parse(&inlined);
    // teckit's `teckit_compile_SOURCES = @top_builddir@/source/Sample-tools/TECkit_Compile.cpp`:
    // sources and link items named from the tree's root are paths of the tree.
    for library in mk.libraries.values_mut() {
        for source in &mut library.sources {
            source.path = makefile_relative(&source.path, directory);
        }
        if !library.libadd.is_empty() {
            library.libadd = library
                .libadd
                .iter()
                .map(|item| makefile_relative(item, directory))
                .collect();
        }
    }
    for program in mk.programs.values_mut() {
        for source in &mut program.sources {
            source.path = makefile_relative(&source.path, directory);
        }
        if !program.ldadd.is_empty() {
            program.ldadd = program
                .ldadd
                .iter()
                .map(|item| makefile_relative(item, directory))
                .collect();
        }
    }
    let makefile_name = file_name(makefile);
    if makefile_name != "Makefile.am" {
        mk.file_name = makefile_name.clone();
    }
    if ["Makefile.in", "Makefile"].contains(&makefile_name.as_str())
        && let Some(src) = src
    {
        let mut scratch: Vec<String> = Vec::new();
        let sink: &mut Vec<String> = match notes.as_deref_mut() {
            Some(notes) => notes,
            None => &mut scratch,
        };
        discover_makefile_in_targets(&mut mk, directory, src, state, sink, &makefile_name);
    }
    let other = other_compiler(&mk);
    if let Some(other) = other
        && (!mk.programs.is_empty() || !mk.libraries.is_empty())
    {
        let where_ = if directory.is_empty() {
            makefile_name.clone()
        } else {
            format!("{directory}/{makefile_name}")
        };
        if let Some(notes) = notes {
            notes.push(format!(
                "{where_}: CC = $({other}): its {} programs and {} libraries are built with another compiler than \
                 the host's (firmware or cross-compiled code); none is emitted. Rules for them belong in the \
                 hand-written BUILD.bazel.",
                mk.programs.len(),
                mk.libraries.len()
            ));
        }
        mk.programs.clear();
        mk.libraries.clear();
    }
    mk
}

static VAR_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$[({]").expect("a valid pattern"));
static WHOLE_SUBST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@([A-Za-z_][A-Za-z0-9_]*)@(?::\.[a-z]+=\.[a-z]+)?$").expect("a valid pattern"));
static COND_CHAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9]").expect("a valid pattern"));
static SRCDIR_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\$\((?:top_)?srcdir\)/").expect("a valid pattern"));
// `$(top_srcdir)/foo.c` is next to the top-level Makefile; from a subdirectory's it names
// another directory, which no source of this Makefile's targets is looked up in (reported
// as having no source next to the Makefile).
static SUBDIR_SOURCE_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\$\(srcdir\)/|\./)").expect("a valid pattern"));
static TOP_SOURCE_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\$\((?:top_)?srcdir\)/|\./)").expect("a valid pattern"));
static EXEEXT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\(EXEEXT\)|@EXEEXT@").expect("a valid pattern"));
static CANONICAL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_@]").expect("a valid pattern"));
static COMPILER_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$[({](?:CC|CXX)[)}]").expect("a valid pattern"));
static VAR_REF_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$[({][A-Za-z_][A-Za-z0-9_]*[)}]").expect("a valid pattern"));
static HEADER_LOOP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bfor\s+\w+\s+in\s+\$[({]([A-Za-z_][A-Za-z0-9_]*)[)}].*\$\((?:pkg)?includedir\)")
        .expect("a valid pattern")
});
static INCLUDE_PREFIX_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"\bINSTALL(?:_DATA)?\b[^;]*\$\((?:pkg)?includedir\)/([A-Za-z0-9_+-]+)(?=\s|;|$)")
        .expect("a valid pattern")
});

/// `line.split()`: the whitespace-separated words of a line, owned.
fn words_of(line: &str) -> Vec<String> {
    line.split_whitespace().map(String::from).collect()
}

/// The reading of one hand-written Makefile's rules: the Makefile, where its sources are
/// looked up, and what the expansion of its words learns along the way.
struct Discovery<'a> {
    /// The Makefile whose programs and libraries are filled in.
    mk: &'a mut gnulibmk::Makefile,
    /// The Makefile's directory, where its sources are looked up.
    here: PathBuf,
    /// `<directory>/<Makefile name>`, the prefix of every note.
    where_: String,
    /// configure's literal substitutions, behind the names a POSIX host gives `@EXEEXT@` /
    /// `@OBJEXT@` and the make-variable spelling of the directory substitutions.
    substs: IndexMap<String, String>,
    /// Expanded word -> the source condition it is under.
    conditions: IndexMap<String, Option<String>>,
    /// Whether a word that differs between the arms of a select() is kept, under its arm's
    /// condition (`arm_condition`); off where the reader has no place for a condition.
    keeps_arms: bool,
    /// Whether the expansion under way is one arm's: the arm's values are in `substs`.
    in_arm: bool,
    /// How many substitutions deep the expansion under way is: a value that names a make
    /// variable is expanded in turn, a few levels down.
    nesting: usize,
    /// The project's state, when the converter has one.
    state: Option<&'a mut ProjectState>,
    /// The report's notes.
    notes: &'a mut Vec<String>,
    /// The prefix a source may carry in front of its Makefile-relative name.
    source_prefix: &'static Regex,
}

impl Discovery<'_> {
    /// The words of a configure-computed list (`@PLATFORM_C_SRC@`, `@LIBOBJS@`), each
    /// registered under the condition configure lists it; None when the converter knows nothing.
    fn computed(&mut self, name: &str) -> Option<Vec<String>> {
        let state = self.state.as_deref_mut()?;
        if let Some(entries) = state.subst_sources.get(name) {
            let mut words = Vec::new();
            for (file, cond) in entries {
                let mut cond_name = None;
                if *cond != df::Cond::TRUE {
                    let slug = COND_CHAR_RE.replace_all(file, "_").to_uppercase();
                    let named = format!("COND_{name}_{slug}");
                    state
                        .src_conditions
                        .entry(named.clone())
                        .or_default()
                        .push(cond.clone());
                    cond_name = Some(named);
                }
                self.conditions.insert(file.clone(), cond_name);
                words.push(file.clone());
            }
            return Some(words);
        }
        if ["LIBOBJS", "LTLIBOBJS"].contains(&name) && !state.libobj_names.is_empty() {
            let mut words = Vec::new();
            for (cond_name, function) in &state.libobj_names {
                // AC_LIBOBJ names an object: its source is in AC_CONFIG_LIBOBJ_DIR, next to the
                // Makefile, or wherever the Makefile's own rule for the object says
                // (tcpdump's `strlcpy.o: $(srcdir)/missing/strlcpy.c`).
                let mut candidates: Vec<String> = Vec::new();
                if !state.libobj_dir.is_empty() {
                    candidates.push(format!("{}/{function}.c", state.libobj_dir));
                }
                candidates.push(format!("{function}.c"));
                let prerequisites = self
                    .mk
                    .rules
                    .get(&format!("{function}.o"))
                    .into_iter()
                    .chain(self.mk.rules.get(&format!("{function}.$(OBJEXT)")))
                    .flatten();
                for prerequisite in prerequisites {
                    let source = SRCDIR_PREFIX_RE.replace(prerequisite, "");
                    if SOURCE_SUFFIXES.iter().any(|s| source.ends_with(s)) {
                        candidates.push(source.into_owned());
                    }
                }
                let libobj_source = candidates.into_iter().find(|c| self.here.join(c).is_file());
                let Some(libobj_source) = libobj_source else {
                    self.notes.push(format!(
                        "{}: AC_LIBOBJ([{function}]): no {function}.c in the libobj directory, next to the \
                         Makefile, or named by a rule for the object; left out",
                        self.where_
                    ));
                    continue;
                };
                self.conditions.insert(libobj_source.clone(), Some(cond_name.clone()));
                words.push(libobj_source);
            }
            return Some(words);
        }
        None
    }

    /// The words spelled out: the Makefile's own variables, then configure's substitutions
    /// (a computed list's files, a literal's words); what neither knows is reported and left out.
    fn expand(&mut self, words: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for word in gnulibmk::expand_variables(words, &self.mk.variables, 0) {
            let mut word = word;
            if VAR_OPEN_RE.is_match(&word) {
                // `tftp.$(O)`, `tftp$(X)`: a variable inside the word (`O = @OBJEXT@` from the
                // included configured file); a make function (`$(filter ...)`) stays unknown.
                word = self.embedded_word(&word);
            }
            if word.contains('@') {
                let whole = WHOLE_SUBST_RE.captures(&word).map(|m| m[1].to_string());
                let listed = match whole {
                    Some(name) => self.computed(&name),
                    None => None,
                };
                if let Some(listed) = listed {
                    out.extend(listed);
                    continue;
                }
                let missing = SUBST_REF_RE
                    .captures_iter(&word)
                    .map(|m| m[1].to_string())
                    .find(|name| !self.substs.contains_key(name));
                if missing.is_some()
                    && let Some(words) = self.arm_words(&word)
                {
                    out.extend(words);
                    continue;
                }
                if missing.is_some() && self.keeps_arms && word.starts_with("-D") && word.contains('=') {
                    // `-DSYSCONFDIR=\"${sysconfdir}\"` among the compile rule's flags: the define
                    // stays, its value a `cppflag:` decision (`sources::define_of`).
                    out.push(word);
                    continue;
                }
                if let Some(missing) = missing {
                    // Once per Makefile: an included rules file names `@CC@` on every link line.
                    let note = format!(
                        "{}: @{missing}@ is computed by configure; its contribution is left out",
                        self.where_
                    );
                    if !self.notes.contains(&note) {
                        self.notes.push(note);
                    }
                    continue;
                }
                let word = SUBST_REF_RE.replace_all(&word, |m: &Captures| self.substs[&m[1]].clone());
                if word.trim().is_empty() {
                    continue;
                }
                let words: Vec<String> = word.split_whitespace().map(String::from).collect();
                if VAR_OPEN_RE.is_match(&word) && self.nesting < 3 {
                    // BIND's `@OPENSSLLINKOBJS@`, which configure sets to `${OPENSSLLINKOBJS}`: the
                    // Makefile's own list, named by the substitution.
                    self.nesting += 1;
                    let expanded = self.expand(&words);
                    self.nesting -= 1;
                    out.extend(expanded);
                    continue;
                }
                out.extend(words);
                continue;
            }
            if word.starts_with("$(") || word.starts_with("${") {
                continue; // an unknown make variable
            }
            out.push(word);
        }
        out
    }

    /// `expand` keeping the words that differ between the arms of a select(), each under its
    /// arm's condition in `conditions`.
    fn expand_arms(&mut self, words: &[String]) -> Vec<String> {
        self.keeps_arms = true;
        let out = self.expand(words);
        self.keeps_arms = false;
        out
    }

    /// The condition of `word` when it applies in one select() arm only.
    fn arm_of(&self, word: &str) -> Option<String> {
        self.conditions
            .get(word)
            .cloned()
            .flatten()
            .filter(|condition| arm_condition_key(condition).is_some())
    }

    /// `word`, which names substitutions without one literal value, spelled out once per arm
    /// of the select() that sets them (`state.subst_arms`): the words every arm agrees on, then
    /// each arm's own, registered under that arm's condition.  None when a substitution is not
    /// set by a select(), the substitutions follow different selects, the reader has no place
    /// for a condition, or a word already has another condition.
    fn arm_words(&mut self, word: &str) -> Option<Vec<String>> {
        if !self.keeps_arms || self.in_arm {
            return None;
        }
        let state = self.state.as_deref()?;
        let mut labels: Option<Vec<String>> = None;
        let mut names: Vec<String> = Vec::new();
        for name in SUBST_REF_RE.captures_iter(word).map(|m| m[1].to_string()) {
            if self.substs.contains_key(&name) || names.contains(&name) {
                continue;
            }
            let arms = state.subst_arms.get(&name)?;
            let own: Vec<String> = arms.keys().cloned().collect();
            if labels.as_ref().is_some_and(|labels| *labels != own) {
                return None;
            }
            labels = Some(own);
            names.push(name);
        }
        let labels = labels?;
        // With every other substitution the same select() sets: an arm's value may name one
        // through a make variable (BIND's `@THREADOPTOBJS@` is `${THREADOPTOBJS}` with threads,
        // which the Makefile spells `@ISC_THREAD_DIR@/condition.@O@`).
        for (name, arms) in &state.subst_arms {
            if !self.substs.contains_key(name) && !names.contains(name) && arms.keys().eq(labels.iter()) {
                names.push(name.clone());
            }
        }
        let values: Vec<Vec<(String, String)>> = labels
            .iter()
            .map(|label| {
                names
                    .iter()
                    .map(|name| (name.clone(), state.subst_arms[name][label].clone()))
                    .collect()
            })
            .collect();
        let mut per_arm: Vec<Vec<String>> = Vec::new();
        self.in_arm = true;
        for arm in values {
            for (name, value) in &arm {
                self.substs.insert(name.clone(), value.clone());
            }
            per_arm.push(self.expand(&[word.to_string()]));
            for (name, _) in &arm {
                self.substs.shift_remove(name);
            }
        }
        self.in_arm = false;
        let shared = |candidate: &String| per_arm.iter().all(|words| words.contains(candidate));
        let mut out: Vec<String> = per_arm[0]
            .iter()
            .filter(|candidate| shared(candidate))
            .cloned()
            .collect();
        // Each word some arm has and another has not, with the arms that have it: `L1,L2` for
        // arms the select names, `!L1,L2` (every arm but those) when the default arm is one.
        let mut own: Vec<(String, String)> = Vec::new();
        for words in &per_arm {
            for candidate in words.iter().filter(|candidate| !shared(candidate)) {
                if own.iter().any(|(other, _)| other == candidate) {
                    continue;
                }
                let has = |label: &String| {
                    let at = labels.iter().position(|l| l == label).expect("a label of the select");
                    per_arm[at].contains(candidate)
                };
                let (with, without): (Vec<&String>, Vec<&String>) = labels.iter().partition(|label| has(label));
                let join = |labels: &[&String]| labels.iter().map(|l| l.as_str()).collect::<Vec<_>>().join(",");
                let key = if with.iter().any(|label| *label == lower::DEFAULT_ARM) {
                    format!("!{}", join(&without))
                } else {
                    join(&with)
                };
                let condition = arm_condition(&key);
                if self
                    .conditions
                    .get(candidate)
                    .is_some_and(|known| known.as_ref() != Some(&condition))
                {
                    return None;
                }
                own.push((candidate.clone(), condition));
            }
        }
        for (candidate, condition) in own {
            self.conditions.insert(candidate.clone(), Some(condition));
            out.push(candidate);
        }
        Some(out)
    }

    /// The sources of a rule's objects: the file of the same name next to the Makefile
    /// (`tcpdump.o` -> `tcpdump.c`), a grammar or scanner, or the template config.status writes
    /// one from; an object without any is reported and left out.
    fn sources_of(&mut self, objects: &[String], owner: &str) -> Vec<gnulibmk::Source> {
        let mut found = Vec::new();
        for obj in objects {
            let stem = self.source_prefix.replace_all(obj, "").into_owned();
            let condition = self.conditions.get(obj).cloned().flatten();
            if SOURCE_SUFFIXES.iter().any(|s| stem.ends_with(s)) && self.here.join(&stem).is_file() {
                found.push(source(stem, condition)); // a computed list names sources
                continue;
            }
            let stem = match stem.rsplit_once('.') {
                Some((before, _)) => before.to_string(),
                None => stem,
            };
            let compiled = SOURCE_SUFFIXES
                .iter()
                .chain(&gnulibmk::LEX_SUFFIXES)
                .chain(&gnulibmk::YACC_SUFFIXES)
                .map(|suffix| format!("{stem}{suffix}"))
                .find(|name| self.here.join(name).is_file());
            if let Some(name) = compiled {
                found.push(source(name, condition));
                continue;
            }
            let template = gnulibmk::YACC_SUFFIXES
                .iter()
                .chain(&gnulibmk::LEX_SUFFIXES)
                .map(|sfx| format!("{stem}{sfx}.in"))
                .find(|name| self.here.join(name).is_file());
            if let Some(template) = template {
                // libpcap's grammar.y: config.status writes it from grammar.y.in.
                let source_name = template[..template.len() - ".in".len()].to_string();
                self.mk.subst_templates.insert(source_name.clone(), template);
                found.push(source(source_name, condition));
            } else {
                self.notes.push(format!(
                    "{}: {owner}: no source for {obj} next to the Makefile; left out",
                    self.where_
                ));
            }
        }
        found
    }

    /// `$(VAR)` inside a word (`-DRL_LIBRARY_VERSION='"$(RL_LIBRARY_VERSION)"'`): the Makefile's
    /// own variables, then configure's literal substitutions.
    fn embedded_word(&self, word: &str) -> String {
        let mut word = word.to_string();
        for _ in 0..4 {
            let replaced = MAKE_VAR_RE.replace_all(&word, |m: &Captures| match self.mk.variables.get(&m[1]) {
                Some(value) => value.join(" "),
                None => m[0].to_string(),
            });
            let replaced = SUBST_REF_RE.replace_all(&replaced, |m: &Captures| {
                self.substs.get(&m[1]).cloned().unwrap_or_else(|| m[0].to_string())
            });
            if replaced == word {
                break;
            }
            word = replaced.into_owned();
        }
        word
    }

    /// `embedded_word` over a list.
    fn embedded(&self, words: &[String]) -> Vec<String> {
        words.iter().map(|word| self.embedded_word(word)).collect()
    }

    /// `embedded(expand(words))`.
    fn expanded(&mut self, words: &[String]) -> Vec<String> {
        let expanded = self.expand(words);
        self.embedded(&expanded)
    }

    /// What `make install` ships, by basename: the files the `install*` rules' install commands
    /// copy (readline's `$(INSTALL_DATA) libreadline.a $(DESTDIR)$(libdir)/libreadline.a`, with
    /// `$(STATIC_LIBS)` and the like expanded).  A Makefile without an install rule ships what
    /// `all` builds: its prerequisites.
    fn installed_names(&mut self) -> IndexSet<String> {
        let mut names: IndexSet<String> = IndexSet::new();
        let mut seen = false;
        let recipes: Vec<Vec<String>> = self
            .mk
            .recipes
            .iter()
            .filter(|(target, _)| target.starts_with("install"))
            .map(|(_, recipe)| recipe.clone())
            .collect();
        for recipe in recipes {
            for line in recipe {
                if !INSTALL_CMD_RE.is_match(&line).unwrap_or(false) {
                    continue;
                }
                seen = true;
                for word in self.expanded(&words_of(&line)) {
                    names.insert(basename(&EXEEXT_RE.replace_all(&word, "")).to_string());
                }
            }
        }
        if !seen {
            let all = self.mk.rules.get("all").cloned().unwrap_or_default();
            names = self
                .expanded(&all)
                .iter()
                .map(|word| basename(word).to_string())
                .collect();
        }
        names
    }
}

static LIBTOOL_OBJECT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.lo\b").expect("a valid pattern"));
static LIBTOOL_ARCHIVE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.la\b").expect("a valid pattern"));

/// The substitutions a hand-written Makefile reads as one text: configure's unconditional
/// literals, and the ones whose every value says the same thing with or without libtool.
///
/// BIND's `context.@O@` and `libirs.@A@`, with `O=lo`, `A=la` under `--with-libtool` and `O=o`,
/// `A=a` without: a substitution whose every value is an object suffix, or every value an
/// archive suffix, names the same source or library whichever one configure picks, and reads
/// as the plain one, as `@OBJEXT@` does.  So does one whose values differ only in that
/// spelling (`BIND9_CO_RULE` = `.c.lo:` or `.c.o:`, `ISC_IPV6_O` = `ipv6.lo` or `ipv6.o`).
fn settled_substs(state: &ProjectState) -> IndexMap<String, String> {
    let mut substs: IndexMap<String, String> = state.literal_substs.clone();
    for (name, values) in &state.subst_values {
        if substs.contains_key(name) || values.is_empty() {
            continue;
        }
        for (suffixes, plain) in [(&OBJECT_SUFFIX_VALUES[..], "o"), (&ARCHIVE_SUFFIX_VALUES[..], "a")] {
            if values.iter().all(|value| suffixes.contains(&value.as_str())) {
                substs.insert(name.clone(), plain.to_string());
            }
        }
        if substs.contains_key(name) || values.len() < 2 {
            continue;
        }
        let plain: IndexSet<String> = values
            .iter()
            .map(|value| {
                let value = LIBTOOL_OBJECT_RE.replace_all(value, ".o");
                LIBTOOL_ARCHIVE_RE.replace_all(&value, ".a").into_owned()
            })
            .collect();
        if plain.len() == 1 {
            substs.insert(name.clone(), plain[0].clone());
        }
    }
    substs
}

/// The other spelling of an archive's name: `libfoo.la` for `libfoo.a` and the reverse; None for
/// a name that is neither.
pub fn archive_twin(archive: &str) -> Option<String> {
    if let Some(stem) = archive.strip_suffix(".la") {
        return Some(format!("{stem}.a"));
    }
    archive.strip_suffix(".a").map(|stem| format!("{stem}.la"))
}

/// `Source(path, condition, None)`: a source of a hand-written Makefile's rule.
fn source(path: String, condition: Option<String>) -> gnulibmk::Source {
    gnulibmk::Source {
        path,
        condition,
        module: None,
        extra: false,
    }
}

/// Programs and libraries of a hand-written Makefile.in (readline, libpcap,
/// tcpdump: autoconf without automake), or of a plain Makefile that includes a
/// file configure writes (tftp-hpa's `-include ../config/MCONFIG`), from its rules.
///
/// A rule whose target is an archive (`libreadline.a: $(OBJECTS)`,
/// `$(LIBNETDISSECT): $(LIBNETDISSECT_OBJ)`) is a library; one whose recipe
/// links with `$(CC) ... -o $@` (`$(PROG): $(OBJ) $(LIBNETDISSECT)`) is a
/// program, with the archives among its prerequisites as what it links.  The
/// objects become the sources of the same name next to the Makefile
/// (`tcpdump.o` -> `tcpdump.c`).  `$(VAR)` comes from the Makefile's own
/// assignments, `@VAR@` from configure's literal substitutions; what neither
/// knows (`@PLATFORM_C_SRC@`, `@LIBOBJS@`) is reported and left out.
fn discover_makefile_in_targets(
    mk: &mut gnulibmk::Makefile,
    directory: &str,
    src: &Path,
    state: Option<&mut ProjectState>,
    notes: &mut Vec<String>,
    makefile_name: &str,
) {
    let here = if directory.is_empty() {
        src.to_path_buf()
    } else {
        src.join(directory)
    };
    let where_ = if directory.is_empty() {
        makefile_name.to_string()
    } else {
        format!("{directory}/{makefile_name}")
    };
    // `tftp$(X)` / `tftp.$(O)` with `X = @EXEEXT@`, `O = @OBJEXT@` from the included configured file: the
    // names on a POSIX host, which is where the sources are looked up.
    // configure's directory substitutions keep their make-variable spelling: the flag pass
    // (`sources._preprocessor_flags`) resolves `-I$(srcdir)/include` and `-I$(top_srcdir)/lib`
    // against the Makefile's directory, as it does for a Makefile.am's.  bash's
    // `BASHINCDIR = ${srcdir}/include` and `topdir = @top_srcdir@` otherwise lose every
    // `-I` that names them.
    let mut substs: IndexMap<String, String> = IndexMap::from([
        ("EXEEXT".to_string(), String::new()),
        ("OBJEXT".to_string(), "o".to_string()),
        ("srcdir".to_string(), "$(srcdir)".to_string()),
        ("top_srcdir".to_string(), "$(top_srcdir)".to_string()),
        ("builddir".to_string(), "$(builddir)".to_string()),
        ("top_builddir".to_string(), "$(top_builddir)".to_string()),
    ]);
    if let Some(state) = state.as_deref() {
        substs.extend(settled_substs(state));
    }
    let mut d = Discovery {
        mk,
        here,
        where_,
        substs,
        conditions: IndexMap::new(),
        keeps_arms: false,
        in_arm: false,
        nesting: 0,
        state,
        notes,
        source_prefix: if directory.is_empty() {
            &TOP_SOURCE_PREFIX_RE
        } else {
            &SUBDIR_SOURCE_PREFIX_RE
        },
    };

    let installed = d.installed_names();
    // What `make` builds: the prerequisites of `all`, by basename.  A program rule outside them
    // (readline's rlptytest, in OTHEREXE alone) is a candidate as an EXTRA_PROGRAMS entry is:
    // no target unless a `program:` decision says so.  No `all` rule: every rule counts.
    let reachable: Option<IndexSet<String>> = d.mk.rules.get("all").cloned().map(|all| {
        d.expanded(&all)
            .iter()
            .map(|w| basename(&EXEEXT_RE.replace_all(w, "")).to_string())
            .collect()
    });
    let mut archive_objects: IndexMap<String, Vec<String>> = IndexMap::new(); // archive -> its objects, for the convenience rules
    let rules: Vec<(String, Vec<String>)> = d.mk.rules.iter().map(|(t, deps)| (t.clone(), deps.clone())).collect();
    // Archives first: a program rule may link one, and a convenience rule (readline's
    // `readline: $(OBJECTS) ... ./libreadline.a`, built by hand from an example) repeats its objects.
    let mut ordered = rules.clone();
    ordered.sort_by_cached_key(|(target, _)| {
        let name = if target.contains('@') {
            d.embedded_word(target)
        } else {
            target.clone()
        };
        if LIBRARY_RE.is_match(&name) { 0 } else { 1 }
    });
    for (target, deps) in &ordered {
        let names = if target.contains('$') {
            d.expand(std::slice::from_ref(target))
        } else if target.contains('@') {
            // `libirs.@SA@:`, `version.@O@:`: a literal substitution inside the target's name.
            vec![d.embedded_word(target)]
        } else {
            vec![target.clone()]
        };
        let [only] = names.as_slice() else {
            continue;
        };
        let name = EXEEXT_RE.replace_all(only, "").into_owned();
        let mut recipe = d.mk.recipes.get(target).cloned().unwrap_or_default();
        if !recipe.iter().any(|line| LINK_RE.is_match(line)) {
            // BIND's `export BASEOBJS="..."; ${FINALBUILDCMD}`: the link command is a variable of
            // the Makefile.  The line reads with it spelled out, the shell's quotes and
            // assignments apart from the words they hold.
            for line in &mut recipe {
                let spelled = MAKE_VAR_RE.replace_all(line, |m: &Captures| {
                    match d.mk.variables.get(&m[1]).map(|words| words.join(" ")) {
                        Some(command) if LINK_RE.is_match(&command) => command,
                        _ => m[0].to_string(),
                    }
                });
                if spelled != *line {
                    // Of the commands spelled out, the ones that link something else (`-o $@tmp0`,
                    // an intermediate) are not the program's link.
                    *line = spelled
                        .split(';')
                        .filter(|command| !LINK_RE.is_match(command) || LINKS_TARGET_RE.is_match(command))
                        .collect::<Vec<_>>()
                        .join(" ")
                        .replace(['"', '\'', '='], " ");
                }
            }
        }
        // An object may be one arm's (`@ISC_THREAD_DIR@/thread.@O@`); anything else a select()
        // picks (an archive, a library) has no arm to go in here.
        let mut prerequisites = d.expand_arms(deps);
        let before = prerequisites.len();
        prerequisites.retain(|p| {
            OBJECT_SUFFIXES.iter().chain(&SOURCE_SUFFIXES).any(|s| p.ends_with(s)) || d.arm_of(p).is_none()
        });
        if prerequisites.len() != before {
            let note = format!(
                "{}: {name} lists prerequisites a select() picks that are not objects; left out",
                d.where_
            );
            if !d.notes.contains(&note) {
                d.notes.push(note);
            }
        }
        // Objects, and the sources a configure-computed list names (`@PLATFORM_C_SRC@`).
        let objects: Vec<String> = prerequisites
            .iter()
            .filter(|p| OBJECT_SUFFIXES.iter().chain(&SOURCE_SUFFIXES).any(|s| p.ends_with(s)))
            .cloned()
            .collect();
        let base = basename(&name).to_string();
        if LIBRARY_RE.is_match(&name) && !objects.is_empty() {
            let canonical = CANONICAL_RE.replace_all(&base, "_").into_owned();
            archive_objects.insert(base.clone(), objects.clone());
            // BIND's `libirs.@SA@: ${OBJS}` and `libirs.la: ${OBJS}`: the static and the libtool
            // rule of one library.  The first is the library; automake's tree finds it under
            // either name.
            let twin = archive_twin(&base);
            let has_twin = twin
                .as_ref()
                .is_some_and(|twin| d.mk.libraries.values().any(|library| library.archive == *twin));
            if !has_twin && !d.mk.libraries.contains_key(&canonical) {
                let sources = d.sources_of(&objects, &base);
                d.mk.libraries.insert(
                    canonical.clone(),
                    gnulibmk::Library {
                        name: canonical,
                        archive: base.clone(),
                        sources,
                        libadd: Vec::new(),
                        installed: installed.contains(&base),
                        include_prefix: None,
                    },
                );
            }
        } else if recipe.iter().any(|line| LINK_RE.is_match(line)) && !objects.is_empty() && !base.contains('.') {
            // The archives among the prerequisites, and the ones the link line names through a
            // variable the prerequisites filter (`$(filter %.a,$(TFTP_LIBS))`).
            let mut linked: Vec<String> = Vec::new();
            for line in recipe.iter().filter(|line| LINK_RE.is_match(line)) {
                linked.extend(d.expanded(&words_of(line)));
            }
            // The objects the link line names besides the prerequisites (BIND's named links
            // `${OBJS} ${UOBJS}` with `UOBJS = unix/os.@O@`, which a sub-make builds).
            let mut objects = objects.clone();
            for word in &linked {
                if OBJECT_SUFFIXES.iter().any(|s| word.ends_with(s)) && !word.contains('$') && !objects.contains(word) {
                    objects.push(word.clone());
                }
            }
            // In the link line's order, which is the one a static link needs (BIND's
            // `${BIND9LIBS} ${ISCCFGLIBS} ${DNSLIBS} ... ${ISCLIBS}`); the prerequisites say what
            // to build first and in no particular order (`${ISCDEPLIBS} ${DNSDEPLIBS}`), so the
            // ones the line does not name come after.
            let archives: Vec<String> = linked
                .iter()
                .filter(|w| LIBRARY_RE.is_match(w))
                .chain(prerequisites.iter().filter(|p| LIBRARY_RE.is_match(p)))
                .cloned()
                .collect::<IndexSet<String>>()
                .into_iter()
                .collect();
            let repeated: Vec<&String> = archives
                .iter()
                .filter(|a| {
                    let own = archive_objects.get(basename(a)).map(Vec::as_slice).unwrap_or(&[]);
                    objects.iter().all(|o| own.contains(o))
                })
                .collect();
            if let Some(first) = repeated.first() {
                d.notes.push(format!(
                    "{}: `{name}` links {first} from the archive's own objects (a convenience target built by hand); \
                     not a program",
                    d.where_
                ));
                continue;
            }
            // The configure substitutions the link line names besides the archives
            // (`$(TERMCAP_LIB)` with `TERMCAP_LIB = @TERMCAP_LIB@`): link variables, as a
            // Makefile.am's `$(X_LIB)` in LDADD.  A variable the Makefile never defines
            // (readline's `$(LIBUTIL)`) is empty under make and nothing here either.
            let mut link_vars: Vec<String> = Vec::new();
            for word in recipe
                .iter()
                .filter(|line| LINK_RE.is_match(line))
                .flat_map(|line| line.split_whitespace())
            {
                if let Some(var) = make_var_name(word)
                    && d.mk.variables.get(&var).is_some_and(|v| *v == [format!("@{var}@")])
                    && !link_vars.iter().any(|w| w == word)
                {
                    link_vars.push(word.to_string());
                }
            }
            let canonical = CANONICAL_RE.replace_all(&base, "_").into_owned();
            if !d.mk.programs.contains_key(&canonical) {
                let sources = d.sources_of(&objects, &base);
                let mut ldadd = archives;
                ldadd.extend(link_vars);
                d.mk.programs.insert(
                    canonical,
                    gnulibmk::Program {
                        name: base.clone(),
                        sources,
                        ldadd,
                        substituted: reachable.as_ref().is_some_and(|r| !r.contains(&base)),
                        default_sources: false,
                        installed: installed.contains(&base),
                    },
                );
            }
        }
    }
    // `include/dns/enumtype.h: gen` with `./gen -s ${srcdir} -t > $@`: a header a rule writes is
    // the directory's built source, as a Makefile.am's BUILT_SOURCES entry is; the targets ask
    // for the rule that writes it.  A header configure writes (its own template, a config
    // header) is configure's.
    for (target, _) in &rules {
        let written = if target.contains('@') {
            d.embedded_word(target)
        } else {
            target.clone()
        };
        // `dnstap.pb-c.c dnstap.pb-c.h: dnstap.proto`: one rule, each file it writes.
        for header in written.split_whitespace().map(String::from) {
            if !header.ends_with(".h")
                || header.contains(['$', '@', '%'])
                || d.mk.recipes.get(target).is_none_or(Vec::is_empty)
                || d.here.join(&header).is_file()
                || d.here.join(format!("{header}.in")).is_file()
            {
                continue;
            }
            let path = if directory.is_empty() {
                header.clone()
            } else {
                format!("{directory}/{header}")
            };
            let configured = d.state.as_deref().is_some_and(|state| {
                state
                    .config_headers
                    .iter()
                    .chain(&state.config_files)
                    .chain(&state.subst_headers)
                    .any(|entry| entry.split(':').next() == Some(path.as_str()))
            });
            if configured || d.mk.built_sources.iter().any(|(name, _)| *name == header) {
                continue;
            }
            if header != *target {
                // The recipe is looked up under the name the sources include.
                let recipe = d.mk.recipes[target].clone();
                d.mk.recipes.entry(header.clone()).or_insert(recipe);
            }
            d.mk.built_sources.push((header, None));
        }
    }
    // `tilde.o: tilde.c` with `$(CC) ... -DREADLINE_LIBRARY -c`: the rule's own -D options,
    // applied to the target that compiles the object (one object's flag on the whole target).
    for (target, _) in &rules {
        let object = if target.contains('@') {
            d.embedded_word(target)
        } else {
            target.clone()
        };
        if !OBJECT_SUFFIXES.iter().any(|s| object.ends_with(s)) || object.contains('$') {
            continue;
        }
        let flags: Vec<String> =
            d.mk.recipes
                .get(target)
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .flat_map(|line| line.split_whitespace())
                .filter(|w| w.starts_with("-D"))
                .map(String::from)
                .collect();
        if flags.is_empty() {
            continue;
        }
        let source = d.sources_of(std::slice::from_ref(&object), &object);
        // (owner name, what the note shows, whether the owner compiles the source).
        let owners: Vec<(String, String, bool)> =
            d.mk.libraries
                .values()
                .map(|l| (l.name.clone(), l.archive.clone(), &l.sources))
                .chain(
                    // A program's flag variable goes by its canonical name (`named_checkconf_CPPFLAGS`).
                    d.mk.programs
                        .iter()
                        .map(|(canonical, p)| (canonical.clone(), p.name.clone(), &p.sources)),
                )
                .map(|(name, shown, sources)| {
                    let compiles = source.first().is_some_and(|s| sources.iter().any(|o| o.path == s.path));
                    (name, shown, compiles)
                })
                .collect();
        for (owner_name, shown, compiles) in owners {
            if !compiles {
                continue;
            }
            let variable = format!("{owner_name}_CPPFLAGS");
            let values = d.mk.variables.entry(variable).or_default();
            for flag in &flags {
                if !values.contains(flag) {
                    values.push(flag.clone());
                }
            }
            d.notes.push(format!(
                "{}: {object}'s rule compiles with {}; applied to {shown} as a whole",
                d.where_,
                flags.join(" ")
            ));
        }
    }
    // The compile rule's flags (`.c.o: $(CC) -c $(CCFLAGS) $<`): the -D and -I options of the
    // variables it names are the directory's preprocessor flags.
    for suffix_rule in [".c.o", ".c.lo", "%.o"] {
        // `.c.@O@:` is the rule of the suffix `@O@` reads as.
        let lines =
            d.mk.recipes
                .iter()
                .find(|(target, _)| {
                    *target == suffix_rule || (target.contains('@') && d.embedded_word(target) == suffix_rule)
                })
                .map(|(_, lines)| lines.clone())
                .unwrap_or_default();
        for line in lines {
            if !COMPILER_REF_RE.is_match(&line) {
                continue;
            }
            let refs: Vec<String> = VAR_REF_WORD_RE
                .find_iter(&line)
                .map(|m| m.as_str().to_string())
                .collect();
            // A flag one arm of a select() passes (`-I${srcdir}/@ISC_THREAD_DIR@/include`,
            // `@CRYPTO@` as `-DOPENSSL`) is the directory's under that arm, as a flag added
            // inside an automake conditional is.
            let words = d.expand_arms(&refs);
            for word in words {
                let arm = d.arm_of(&word);
                let flag = d.embedded_word(&word);
                if !(flag.starts_with("-D") || flag.starts_with("-I")) || flag == "-D" || flag == "-I" {
                    continue;
                }
                match arm {
                    Some(condition) => {
                        let entry = (flag, condition);
                        let values = d.mk.conditional_variables.entry("AM_CPPFLAGS".to_string()).or_default();
                        if !values.contains(&entry) {
                            values.push(entry);
                        }
                    }
                    None => {
                        let values = d.mk.variables.entry("AM_CPPFLAGS".to_string()).or_default();
                        if !values.contains(&flag) {
                            values.push(flag);
                        }
                    }
                }
            }
        }
    }
    // `for i in $(PUBHDR); do $(INSTALL_DATA) $(srcdir)/$$i $(DESTDIR)$(includedir)/$$i; done`: the
    // headers the install rule copies under includedir are the public ones (libpcap's PUBHDR;
    // readline's INSTALLED_HEADERS already parse as a `*_HEADERS` variable).
    let mut known_headers: IndexSet<String> = d.mk.installed_headers.iter().map(|h| h.path.clone()).collect();
    let recipe_lines: Vec<String> = d.mk.recipes.values().flatten().cloned().collect();
    for line in &recipe_lines {
        if let Some(m) = HEADER_LOOP_RE.captures(line) {
            let listed = d.mk.variables.get(&m[1]).cloned().unwrap_or_default();
            for header in d.expand(&listed) {
                if header.ends_with(".h") && !known_headers.contains(&header) && d.here.join(&header).is_file() {
                    d.mk.installed_headers.push(source(header.clone(), None));
                    known_headers.insert(header);
                }
            }
        }
    }
    // `$(INSTALL_DATA) $(srcdir)/$$f $(DESTDIR)$(includedir)/readline`: headers installed into a
    // subdirectory of includedir, which consumers spell in their includes.  libpcap's
    // `$(includedir)/$$i` keeps each header's own path (`pcap/pcap.h`): no prefix.
    for line in &recipe_lines {
        // The directory is the last word of the install command (`... ; done` may follow on a
        // joined logical line); a header installed by name (`.../foo.h`) is not a directory.
        if let Some(prefix) = INCLUDE_PREFIX_RE
            .captures(line)
            .ok()
            .flatten()
            .and_then(|m| m.get(1))
            .map(|g| g.as_str().to_string())
        {
            for library in d.mk.libraries.values_mut() {
                // Python's `or`: an empty prefix counts as none.
                if library.include_prefix.as_deref().is_none_or(str::is_empty) {
                    library.include_prefix = Some(prefix.clone());
                }
            }
        }
    }
}

/// `src.rglob(name)`: every entry (file, directory or symlink) called `name` under `src`, as
/// (path, posix path relative to `src`), symlinked directories not entered and unreadable ones
/// passed over, in directory order.
fn rglob_named(src: &Path, name: &str) -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, rel: &str, name: &str, out: &mut Vec<(PathBuf, String)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let entry_name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = if rel.is_empty() {
                entry_name.clone()
            } else {
                format!("{rel}/{entry_name}")
            };
            let path = entry.path();
            if entry_name == name {
                out.push((path.clone(), child_rel.clone()));
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                walk(&path, &child_rel, name, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(src, "", name, &mut out);
    out
}

/// Which kind of autoconf project this is, and what to expect of the output (docs/src/convert.md,
/// "Which projects"): automake file lists (1), hand-written declarative Makefile.in (2), or make logic
/// the converter does not follow, so configuration targets only (3).
pub fn project_shape(src: &Path, package: &Package) -> io::Result<String> {
    let targets = package
        .after
        .iter()
        .filter(
            |s| matches!(s, Statement::Rule(r) if ["cc_library", "cc_binary", "cc_test"].contains(&r.kind.as_str())),
        )
        .count();
    let automake = !rglob_named(src, "Makefile.am").is_empty();
    let mut makefile_ins: Vec<String> = rglob_named(src, "Makefile.in")
        .into_iter()
        .map(|(_, rel)| rel)
        .filter(|rel| !rel.split('/').any(|part| part.starts_with('.')))
        .collect();
    makefile_ins.sort();
    if automake {
        return Ok(
            "Project shape: autoconf + automake (class 1); the programs and libraries come from the Makefile.am files."
                .to_string(),
        );
    }
    if makefile_ins.is_empty() {
        makefile_ins = plain_makefile_dirs(src)?
            .into_iter()
            .map(|d| {
                if d.is_empty() {
                    "Makefile".to_string()
                } else {
                    format!("{d}/Makefile")
                }
            })
            .collect();
    }
    let listed = || {
        format!(
            "{}{}",
            makefile_ins[..makefile_ins.len().min(4)].join(", "),
            if makefile_ins.len() > 4 { ", ..." } else { "" }
        )
    };
    if !makefile_ins.is_empty() && targets > 0 {
        return Ok(format!(
            "Project shape: autoconf + hand-written Makefiles (class 2); the programs and libraries come from the \
             rules of {}. Check them against the Makefiles: the reader follows literal lists, not make functions.",
            listed()
        ));
    }
    if !makefile_ins.is_empty() {
        return Ok(format!(
            "Project shape: autoconf with a build defined in make logic the converter does not follow (class 3): {} \
             yielded no programs or libraries. The output is the configuration (the autoconf target and its \
             headers); write the build targets by hand.",
            listed()
        ));
    }
    Ok(
        "Project shape: autoconf without Makefiles (class 3): the output is the configuration only; write the build \
        targets by hand."
            .to_string(),
    )
}

/// The directories of the Makefiles AC_CONFIG_FILES writes (`examples/Makefile`), top level excluded.
pub fn configured_makefile_dirs(state: &ProjectState) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for entry in &state.config_files {
        let output = entry.split_once(':').map(|(before, _)| before).unwrap_or(entry).trim();
        if basename(output) == "Makefile" && output.contains('/') {
            let directory = output
                .rsplit_once('/')
                .map(|(before, _)| before)
                .unwrap_or("")
                .trim_matches('/');
            if !directory.is_empty() && !out.iter().any(|d| d == directory) {
                out.push(directory.to_string());
            }
        }
    }
    out
}

/// `(directory, Makefile.am or Makefile.in, text)` for the top level and
/// every SUBDIRS directory under it, build-only directories left out.  A
/// directory without automake (a hand-written Makefile.in) is read for its
/// rules instead; `extra` names the directories whose Makefile AC_CONFIG_FILES
/// writes (readline's examples/), which no SUBDIRS reaches.
pub fn automake_tree(
    src: &Path,
    skip: &IndexSet<String>,
    extra: &[String],
) -> io::Result<Vec<(String, PathBuf, String)>> {
    let mut out: Vec<(String, PathBuf, String)> = Vec::new();
    let mut queue: VecDeque<String> = VecDeque::from([String::new()]);
    queue.extend(
        extra
            .iter()
            .filter(|d| {
                !d.is_empty() && !skip.contains(*d) && !SKIP_SUBDIRS.contains(&d.split('/').next().unwrap_or(""))
            })
            .cloned(),
    );
    if !src.join("Makefile.am").is_file() && !src.join("Makefile.in").is_file() {
        // Plain Makefiles that include a file configure writes (tftp-hpa): the
        // top one recurses with `$(MAKE) -C`, not SUBDIRS, so each is found by its include.
        queue.extend(plain_makefile_dirs(src)?.into_iter().filter(|d| !skip.contains(d)));
    }
    let mut seen: IndexSet<String> = IndexSet::new();
    while let Some(directory) = queue.pop_front() {
        let base = if directory.is_empty() {
            src.to_path_buf()
        } else {
            src.join(&directory)
        };
        let makefile = ["Makefile.am", "Makefile.in"]
            .iter()
            .map(|name| base.join(name))
            .find(|path| path.is_file())
            .unwrap_or_else(|| base.join("Makefile"));
        if seen.contains(&directory) || !makefile.is_file() {
            continue;
        }
        if file_name(&makefile) == "Makefile" && !includes_configured_file(&makefile)? {
            continue;
        }
        seen.insert(directory.clone());
        let text = gnulibmk::read_makefile(&makefile, src, 0)?; // `include` fragments spliced in
        let mk = gnulibmk::parse(&text);
        // Conditional SUBDIRS too (`if ENABLE_EXTENSIONS`): their targets exist either way.
        let dist_subdirs = mk.variables.get("DIST_SUBDIRS").cloned().unwrap_or_default();
        for sub in mk.subdirs.iter().chain(&dist_subdirs) {
            let sub = sub.trim_matches('/');
            if sub.is_empty()
                || sub == "."
                || sub.starts_with('$')
                || SKIP_SUBDIRS.contains(&sub.split('/').next().unwrap_or(""))
            {
                continue;
            }
            let path = if directory.is_empty() {
                sub.to_string()
            } else {
                format!("{directory}/{sub}")
            };
            if skip.contains(&path) {
                continue; // an AC_CONFIG_SUBDIRS directory: a package of its own (gawk's extension/)
            }
            queue.push_back(path);
        }
        out.push((directory, makefile, text));
    }
    Ok(out)
}

static PLAIN_INCLUDE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^-?s?include\s+(\S+)[ \t]*$").expect("a valid pattern"));

/// A plain Makefile is part of the configured build when it includes a file configure writes:
/// an `include` whose target is absent but has a `.in` template (`-include ../config/MCONFIG`).
fn includes_configured_file(makefile: &Path) -> io::Result<bool> {
    let text = read_text(makefile)?;
    let parent = makefile.parent().unwrap_or(Path::new(""));
    for m in PLAIN_INCLUDE_RE.captures_iter(&text) {
        let target = &m[1];
        if target.contains("$(") {
            continue;
        }
        let path = parent.join(target);
        let template = path.with_file_name(format!("{}.in", file_name(&path)));
        if !path.is_file() && template.is_file() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The directories of the plain Makefiles (no Makefile.am / Makefile.in beside them) that include
/// a file configure writes, nearest the root first; build-only directories left out.
fn plain_makefile_dirs(src: &Path) -> io::Result<Vec<String>> {
    let mut makefiles = rglob_named(src, "Makefile");
    makefiles.sort_by_cached_key(|(_, rel)| (rel.split('/').count(), rel.clone()));
    let mut out = Vec::new();
    for (makefile, rel) in makefiles {
        let directory = rel.rsplit_once('/').map(|(before, _)| before).unwrap_or("");
        let parts: Vec<&str> = if directory.is_empty() {
            Vec::new()
        } else {
            directory.split('/').collect()
        };
        if parts
            .iter()
            .any(|part| part.starts_with('.') || SKIP_SUBDIRS.contains(part))
        {
            continue;
        }
        let parent = makefile.parent().unwrap_or(Path::new(""));
        if parent.join("Makefile.am").is_file() || parent.join("Makefile.in").is_file() {
            continue;
        }
        if includes_configured_file(&makefile)? {
            out.push(directory.to_string());
        }
    }
    Ok(out)
}

/// Every program of the tree, as the cc_binary names they take.
pub fn program_names(src: &Path, skip: &IndexSet<String>) -> io::Result<IndexSet<String>> {
    let mut out: IndexSet<String> = IndexSet::new();
    for (directory, makefile, text) in automake_tree(src, skip, &[])? {
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let mk = parse_tree_makefile(&directory, &makefile, &text, Some(src), None, None);
        out.extend(mk.programs.values().map(|p| format!("{prefix}{}", p.name)));
    }
    Ok(out)
}

/// The `cc_library` name for an automake library and, when needed, the
/// alias that carries its archive name.
///
/// rules_cc names the output `lib<name>.a`, so `libfoo.a` is a rule called
/// `foo`. When a program `foo` already takes that name the library becomes
/// `lib/foo` (output `lib/libfoo.a`) and an alias `libfoo` keeps the archive
/// name addressable. Archives without the prefix (automake modules such as
/// `plugin.la`) keep their name.
pub fn library_target(directory: &str, archive: &str, taken: &IndexSet<String>) -> (String, Option<String>) {
    // `lib/libnvc.a` (automake subdir-objects): the directory stays in front of
    // the name, the `lib` prefix logic applies to the file name.
    let (subdir, mut stem) = archive.rsplit_once('/').unwrap_or(("", archive));
    for suffix in [".a", ".la"] {
        stem = stem.strip_suffix(suffix).unwrap_or(stem);
    }
    let mut prefix = if directory.is_empty() || directory == "." {
        String::new()
    } else {
        format!("{directory}/")
    };
    if !subdir.is_empty() {
        prefix.push_str(subdir.trim_matches('/'));
        prefix.push('/');
    }
    let Some(bare) = stem.strip_prefix("lib").filter(|_| stem != "lib") else {
        return (format!("{prefix}{stem}"), None);
    };
    let name = format!("{prefix}{bare}");
    if !taken.contains(&name) {
        return (name, None);
    }
    (format!("{prefix}lib/{bare}"), Some(format!("{prefix}{stem}")))
}

/// `--enable-usb` / `--with-pcap` for a flag atom's option name.
pub fn option_switch(state: &ProjectState, name: &str) -> String {
    match state.flags.get(name) {
        None => format!("--enable-{}", name.replace('_', "-")),
        Some(flag) => format!(
            "--{}-{}",
            if flag.macro_ == "AC_ARG_WITH" { "with" } else { "enable" },
            flag.option
        ),
    }
}

static MAKE_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$[({]([A-Za-z_][A-Za-z0-9_]*)[)}]").expect("a valid pattern"));
static MAKE_VAR_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\$\(([A-Za-z_][A-Za-z0-9_]*)\)$").expect("a valid pattern"));

/// The variable name of a word that is one `$(VAR)` reference and nothing else; None otherwise.
pub fn make_var_name(word: &str) -> Option<String> {
    MAKE_VAR_WORD_RE.captures(word).map(|m| m[1].to_string())
}

/// `$(VAR)` references in a define's value: the Makefile.am's own
/// variables, configure's unconditional literal substitutions
/// (`AC_SUBST([pkgextensiondir], ['${pkglibdir}'])`), then automake's
/// directories at their defaults.  `depth` is 0 at the top.
pub fn expand_make_text(text: &str, mk: &gnulibmk::Makefile, state: &ProjectState, depth: usize) -> String {
    MAKE_VAR_RE
        .replace_all(text, |m: &Captures| {
            let name = &m[1];
            if name == "PACKAGE" {
                return state.tarname.clone();
            }
            let value = if let Some(words) = mk.variables.get(name) {
                words.join(" ")
            } else if let Some(value) = state.literal_substs.get(name) {
                value.clone()
            } else if let Some(value) = INSTALL_DIRS.get(name) {
                value.to_string()
            } else {
                return m[0].to_string();
            };
            if depth < 8 {
                expand_make_text(&value, mk, state, depth + 1)
            } else {
                m[0].to_string()
            }
        })
        .into_owned()
}

/// The substitutions configure sets to one literal unconditionally.
pub fn literal_substs(main: &Target) -> IndexMap<String, String> {
    let mut out: IndexMap<String, String> = IndexMap::new();
    for item in &main.checks {
        let CheckItem::Call(call) = item else {
            continue;
        };
        if call.fn_name == "checks.AC_SUBST"
            && let [AttrValue::Str(name), AttrValue::Str(value)] = call.args.as_slice()
            && !["requires", "condition"].iter().any(|k| call.kwargs.contains_key(*k))
        {
            out.insert(name.clone(), value.trim_matches('\'').to_string());
        }
    }
    out
}

static SUBST_FILES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^ac_subst_files='([^']*)'").expect("a valid pattern"));
// The file a subst-file variable names: `"$srcdir/lib/isc/api"`, `$BIND9_TOP_BUILDDIR/make/rules`.
static SUBST_FILE_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\$\{?[A-Za-z_][A-Za-z0-9_]*\}?/)?([A-Za-z0-9_+.-]+(?:/[A-Za-z0-9_+.-]+)*)$")
        .expect("a valid pattern")
});
// A line that is one substitution and nothing else: where config.status puts a file's text.
static SUBST_FILE_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^@([A-Za-z_][A-Za-z0-9_]*)@[ \t]*$").expect("a valid pattern"));

/// The AC_SUBST_FILE variables of the expanded configure script and the file of the tree each
/// names, from the project root.  config.status replaces `@NAME@` with the text of the file the
/// variable holds: one in the sources (BIND's `LIBISC_API="$srcdir/lib/isc/api"`), or one
/// configure writes from a template (`BIND9_MAKE_RULES=$BIND9_TOP_BUILDDIR/make/rules`, from
/// `make/rules.in`).  A variable the script assigns anything else, or two different files, is
/// left out: its text is configure's choice.
pub fn subst_files(expanded: &str, src: &Path) -> IndexMap<String, String> {
    let mut out: IndexMap<String, String> = IndexMap::new();
    let Some(listed) = SUBST_FILES_RE.captures(expanded) else {
        return out;
    };
    for name in listed[1].split_whitespace() {
        let assignment = Regex::new(&format!(r"(?m)^[ \t]*{}=(.*)$", regex::escape(name))).expect("a valid pattern");
        let mut files: IndexSet<Option<String>> = IndexSet::new();
        for captures in assignment.captures_iter(expanded) {
            let value = captures[1].trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            let file = SUBST_FILE_VALUE_RE
                .captures(value)
                .map(|m| m[1].to_string())
                .filter(|path| !path.split('/').any(|part| part == ".."))
                .and_then(|path| {
                    [path.clone(), format!("{path}.in")]
                        .into_iter()
                        .find(|candidate| src.join(candidate).is_file())
                });
            files.insert(file);
        }
        if files.len() == 1
            && let Some(Some(file)) = files.first()
        {
            out.insert(name.to_string(), file.clone());
        }
    }
    out
}

/// A hand-written Makefile with the text of its AC_SUBST_FILE lines in place (`@LIBIRS_API@`,
/// `@BIND9_MAKE_RULES@`), and theirs in turn, as config.status writes it.
fn with_subst_files(text: &str, src: &Path, files: &IndexMap<String, String>, depth: usize) -> String {
    if files.is_empty() || depth > 3 || !SUBST_FILE_LINE_RE.is_match(text) {
        return text.to_string();
    }
    SUBST_FILE_LINE_RE
        .replace_all(text, |m: &Captures| {
            let included = files.get(&m[1]).and_then(|file| read_text(&src.join(file)).ok());
            match included {
                Some(included) => with_subst_files(included.trim_end_matches('\n'), src, files, depth + 1),
                None => m[0].to_string(),
            }
        })
        .into_owned()
}

/// `str(value)` of a Python `str | int` (a bool is an int): None for any other value.
fn scalar_text(value: Option<&AttrValue>) -> Option<String> {
    match value? {
        AttrValue::Str(text) => Some(text.clone()),
        AttrValue::Int(number) => Some(number.to_string()),
        AttrValue::Bool(flag) => Some(if *flag { "True" } else { "False" }.to_string()),
        _ => None,
    }
}

/// The substitutions one select() of `main` sets to a literal in every one of its arms and
/// nowhere else: variable -> arm label -> value.  A variable some arm leaves alone, or sets
/// under a further condition, is configure's to compute and is left out.
pub fn subst_arms(main: &Target) -> IndexMap<String, IndexMap<String, String>> {
    let literal = |item: &CheckItem| match item {
        CheckItem::Call(call) if call.fn_name == "checks.AC_SUBST" => match call.args.as_slice() {
            [AttrValue::Str(name), AttrValue::Str(value)] => {
                let plain = !["requires", "condition"].iter().any(|k| call.kwargs.contains_key(*k));
                Some((name.clone(), plain.then(|| value.trim_matches('\'').to_string())))
            }
            [AttrValue::Str(name), ..] => Some((name.clone(), None)),
            _ => None,
        },
        _ => None,
    };
    let mut out: IndexMap<String, IndexMap<String, String>> = IndexMap::new();
    let mut unsettled: IndexSet<String> = main.checks.iter().filter_map(literal).map(|(name, _)| name).collect();
    for arms in main.selects.values() {
        let mut family: IndexMap<String, IndexMap<String, String>> = IndexMap::new();
        for (label, items) in arms {
            for (name, value) in items.iter().filter_map(literal) {
                match value {
                    Some(value) => {
                        family.entry(name).or_default().insert(label.clone(), value);
                    }
                    None => {
                        unsettled.insert(name);
                    }
                }
            }
        }
        for (name, values) in family {
            // Every arm of the select, and no other select.
            if values.len() != arms.len() || out.contains_key(&name) {
                unsettled.insert(name);
            } else {
                out.insert(name, values);
            }
        }
    }
    out.retain(|name, _| !unsettled.contains(name));
    out
}

/// The name discovery gives the condition of a word that applies in one select() arm: an
/// automake conditional's place (`Source::condition`, `conditional_variables`), decided as the
/// arm `key` (`arm_dict`'s spelling: a label, or `!L1,L2` for the default arm).
pub fn arm_condition(key: &str) -> String {
    format!("{ARM_CONDITION_PREFIX}{key}")
}

/// The arm key of a condition `arm_condition` named; None for an automake conditional.
pub fn arm_condition_key(condition: &str) -> Option<&str> {
    condition.strip_prefix(ARM_CONDITION_PREFIX)
}

/// What sets `arm_condition`'s names apart from an automake conditional's (an identifier).
const ARM_CONDITION_PREFIX: &str = "select:";

/// Every literal the main target's AC_SUBSTs give a variable, whatever the condition: the
/// plain value, a `condition` check's `if_true` and `if_false`, the values of the select() arms.
pub fn subst_values(main: &Target) -> IndexMap<String, Vec<String>> {
    let mut out: IndexMap<String, Vec<String>> = IndexMap::new();
    for items in std::iter::once(&main.checks).chain(main.arm_lists()) {
        for item in items {
            let CheckItem::Call(call) = item else {
                continue;
            };
            if call.fn_name != "checks.AC_SUBST" {
                continue;
            }
            let Some(AttrValue::Str(name)) = call.args.first() else {
                continue;
            };
            let values: Vec<Option<&AttrValue>> = if call.args.len() > 1 {
                vec![call.args.get(1)]
            } else {
                vec![call.kwargs.get("if_true"), call.kwargs.get("if_false")]
            };
            for value in values {
                if let Some(text) = scalar_text(value) {
                    let known = out.entry(name.clone()).or_default();
                    if !known.contains(&text) {
                        known.push(text);
                    }
                }
            }
        }
    }
    out
}

/// The C token a Makefile's shell quoting spells: `'"x"'` and `"\"x\""` are `"x"`.
pub fn shell_unquote(text: &str) -> String {
    if text.len() >= 2 && text.starts_with('\'') && text.ends_with('\'') {
        return text[1..text.len() - 1].to_string();
    }
    if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        return text[1..text.len() - 1].replace("\\\"", "\"");
    }
    text.to_string()
}

/// `$(LDADD)` and other variables of the same Makefile.am, spelled out.  `depth` is 0 at the top.
pub fn expand_make_vars(items: &[String], mk: &gnulibmk::Makefile, depth: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let known = make_var_name(item)
            .and_then(|name| mk.variables.get(&name))
            .filter(|_| depth < 4);
        match known {
            Some(words) => out.extend(expand_make_vars(words, mk, depth + 1)),
            None => out.push(item.clone()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Call, Rule};
    use crate::translate::FlagInfo;

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    fn set(items: &[&str]) -> IndexSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn paths(sources: &[gnulibmk::Source]) -> Vec<&str> {
        sources.iter().map(|s| s.path.as_str()).collect()
    }

    fn flag(macro_: &str, option: &str) -> FlagInfo {
        FlagInfo {
            macro_: macro_.to_string(),
            option: option.to_string(),
            help: String::new(),
            default: false,
            build_default: None,
            takes_value: false,
            value_default: String::new(),
        }
    }

    /// `libfoo.a` -> `foo`; `lib/foo` plus a `libfoo` alias only when a program `foo` exists;
    /// an archive in a subdirectory (`lib/libnvc.a`) keeps the directory in front.
    #[test]
    fn test_library_target_names() {
        assert_eq!(library_target("", "libgzip.a", &set(&[])), ("gzip".to_string(), None));
        assert_eq!(
            library_target("", "libnvc.a", &set(&["nvc"])),
            ("lib/nvc".to_string(), Some("libnvc".to_string()))
        );
        assert_eq!(
            library_target("src", "libssh2.la", &set(&[])),
            ("src/ssh2".to_string(), None)
        );
        assert_eq!(
            library_target("", "lib/libnvc.a", &set(&[])),
            ("lib/nvc".to_string(), None)
        );
        assert_eq!(
            library_target("", "lib/libnvc.a", &set(&["lib/nvc"])),
            ("lib/lib/nvc".to_string(), Some("lib/libnvc".to_string()))
        );
        assert_eq!(library_target("", "plugin.la", &set(&[])), ("plugin".to_string(), None));
        // The directory `.` is the top level; a subdirectory's slashes are trimmed; `lib` alone is kept.
        assert_eq!(library_target(".", "libx.la", &set(&[])), ("x".to_string(), None));
        assert_eq!(
            library_target("d", "sub//lib.a", &set(&[])),
            ("d/sub/lib".to_string(), None)
        );
        assert_eq!(
            library_target("d", "libx.a", &set(&["d/x"])),
            ("d/lib/x".to_string(), Some("d/libx".to_string()))
        );
    }

    /// A computed SUBDIRS plus children with their own configure.ac: texlive's libs/.
    #[test]
    fn test_configured_subdirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("Makefile.am"), "SUBDIRS = . $(MAKE_SUBDIRS)\n");
        for (child, has_configure) in [("zlib", true), ("mpfi", true), ("doc", true), ("am", false)] {
            fs::create_dir(root.join(child)).unwrap();
            if has_configure {
                write(&root.join(child).join("configure.ac"), "AC_INIT\n");
            }
        }
        assert_eq!(configured_subdirs(root, &set(&["zlib"])).unwrap(), strings(&["mpfi"]));
        write(&root.join("Makefile.am"), "SUBDIRS = zlib mpfi\n");
        assert_eq!(configured_subdirs(root, &set(&[])).unwrap(), Vec::<String>::new());
    }

    /// `DIST_SUBDIRS +=` counts, `configure.in` counts, hidden directories are not skipped, files are.
    #[test]
    fn test_configured_subdirs_dist_and_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("Makefile.am"), "DIST_SUBDIRS += foo $(MAKE_SUBDIRS)\n");
        for child in ["b", "a", ".hidden"] {
            write(&root.join(child).join("configure.in"), "");
        }
        write(&root.join("file"), "");
        assert_eq!(
            configured_subdirs(root, &set(&[])).unwrap(),
            strings(&[".hidden", "a", "b"])
        );
        assert_eq!(
            project_shape(root, &Package::new("", "")).unwrap(),
            "Project shape: autoconf + automake (class 1); the programs and libraries come from the Makefile.am files."
        );
    }

    /// The `if COND ... endif` block with nested conditionals, CRLF input and trailing blanks;
    /// an unclosed block or an absent conditional gives nothing.
    #[test]
    fn test_am_block() {
        let text = "foo = 1\r\nif COND\n  x = 1\n  if INNER\n  y = 2  \n  endif\nendif\nif COND\nz=3\n";
        let block = |lines: &[&str]| {
            dec::ContextValue::List(lines.iter().map(|l| dec::ContextValue::Str(l.to_string())).collect())
        };
        assert_eq!(
            am_block(text, "Makefile.am", "COND"),
            IndexMap::from([(
                "Makefile.am:2-7".to_string(),
                block(&["if COND", "  x = 1", "  if INNER", "  y = 2", "  endif", "endif"])
            )])
        );
        assert_eq!(
            am_block(text, "Makefile.am", "INNER"),
            IndexMap::from([(
                "Makefile.am:4-6".to_string(),
                block(&["  if INNER", "  y = 2", "  endif"])
            )])
        );
        assert!(am_block("if OPEN\nx=1\n", "f", "OPEN").is_empty());
        assert!(am_block("", "f", "X").is_empty());
    }

    /// A Makefile.am that sets CC to another compiler (grub-core's `CC=$(TARGET_CC)`) builds
    /// firmware, not host code: its programs and libraries are left out and reported.
    #[test]
    fn test_other_compiler_makefile_emits_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let text = "CC=$(TARGET_CC)\nCPP=$(TARGET_CC)\nplatform_PROGRAMS = kernel.exec disk.module\n\
                    kernel_exec_SOURCES = kern/main.c\ndisk_module_SOURCES = lib/disk.c\n\
                    noinst_LIBRARIES = libgnu.a\nlibgnu_a_SOURCES = x.c\nnoinst_HEADERS = kern/x.h\n";
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile(
            "grub-core",
            &tmp.path().join("Makefile.am"),
            text,
            Some(tmp.path()),
            None,
            Some(&mut notes),
        );
        assert!(mk.programs.is_empty());
        assert!(mk.libraries.is_empty());
        assert_eq!(paths(&mk.private_headers), ["kern/x.h"]);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("grub-core/Makefile.am: CC = $(TARGET_CC): its 2 programs and 1 libraries"));
        // The host side's `CC = @CC@`-style assignments do not count.
        let host = parse_tree_makefile(
            "",
            &tmp.path().join("Makefile.am"),
            "CC = $(CC)\nbin_PROGRAMS = x\nx_SOURCES = x.c\n",
            None,
            None,
            Some(&mut notes),
        );
        assert_eq!(host.programs.keys().collect::<Vec<_>>(), ["x"]);
    }

    /// `CC` / `CXX` set to one other variable reference, and nothing else.
    #[test]
    fn test_other_compiler() {
        let cases = [
            ("CC=$(TARGET_CC)\n", Some("TARGET_CC")),
            ("CXX = ${HOST_CXX}\n", Some("HOST_CXX")),
            ("CC = $(CC)\n", None),
            ("CC = gcc $(X)\n", None),
            ("CXX = $(CC)\n", None),
        ];
        for (text, expected) in cases {
            assert_eq!(other_compiler(&gnulibmk::parse(text)).as_deref(), expected, "{text:?}");
        }
    }

    /// Programs in SUBDIRS are found; the `tests` directory is not (the rest of the Python test
    /// exercises `automake._programs_tree`).
    #[test]
    fn test_automake_tree_and_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            &root.join("Makefile.am"),
            "SUBDIRS = lib src tests\nnoinst_LIBRARIES = libver.a libfoo.a\nlibver_a_SOURCES = version.c\n\
             libver_a_LIBADD = $(LIBINTL)\nlibfoo_a_SOURCES = foo.c\nbin_PROGRAMS = foo\nfoo_SOURCES = cli.c\n",
        );
        write(
            &root.join("lib/Makefile.am"),
            "noinst_LIBRARIES = libbar.a\nlibbar_a_SOURCES = a.c\n",
        );
        for name in [
            "version.c",
            "foo.c",
            "cli.c",
            "lib/a.c",
            "src/main.c",
            "src/util.c",
            "src/parse.y",
            "src/scan.l",
        ] {
            write(&root.join(name), "");
        }
        write(
            &root.join("src/Makefile.am"),
            "bin_PROGRAMS = foo\nAM_YFLAGS = -d\nfoo_SOURCES = main.c util.c parse.y scan.l\n\
             pkgdatadir = $(datadir)/awk\nDEFPATH='\".$(PATH_SEPARATOR)$(pkgdatadir)\"'\n\
             DEFLIBPATH=\"\\\"$(pkgextensiondir)\\\"\"\n\
             DEFS = -DGAWK -DHAVE_CONFIG_H -DDEFPATH=$(DEFPATH) -DDEFLIBPATH=$(DEFLIBPATH) -DSHLIBEXT=$(SHLIBEXT) \
             -DLOCALEDIR='\"$(datadir)/locale\"' -I\"$(srcdir)/..\" -I$(top_srcdir)/lib\n\
             LDADD = ../lib/libbar.a ../libver.a $(LIBINTL) -lm\n\
             $(srcdir)/parse.c: parse.y\n\t$(YACC) -o $@ -p zz $<\n",
        );
        write(&root.join("tests/Makefile.am"), "check_PROGRAMS = t\nt_SOURCES = t.c\n");
        let tree = automake_tree(root, &set(&[]), &[]).unwrap();
        assert_eq!(
            tree.iter().map(|(d, _, _)| d.as_str()).collect::<Vec<_>>(),
            ["", "lib", "src"]
        );
        assert_eq!(tree[1].1, root.join("lib/Makefile.am"));
        assert_eq!(program_names(root, &set(&[])).unwrap(), set(&["foo", "src/foo"]));
        assert_eq!(program_names(root, &set(&["src"])).unwrap(), set(&["foo"]));
    }

    /// An autoconf project without automake: libraries and programs from Makefile.in's rules, the
    /// install rule saying which of them `make install` ships, `@LIBOBJS@` resolved through the
    /// object's own rule and `@V_PCAPDEP@` reported.
    #[test]
    fn test_makefile_in_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let text = "CSRC = fptype.c tcpdump.c\nLIBSRC = print.c @LOCALSRC@\nOBJ = $(CSRC:.c=.o)\n\
                    LIBOBJ = $(LIBSRC:.c=.o) @LIBOBJS@\nPROG = tcpdump\nLIB = libnetdissect.a\n\
                    TERMCAP_LIB = @TERMCAP_LIB@\n\
                    all: $(PROG)\n\
                    $(PROG): $(OBJ) @V_PCAPDEP@ $(LIB)\n\t@rm -f $@\n\
                    \t$(CC) $(CFLAGS) -o $@ $(OBJ) $(LIB) $(LIBS) $(TERMCAP_LIB) $(LIBUTIL)\n\
                    extra: extra.o $(LIB)\n\t$(CC) $(CFLAGS) -o $@ extra.o $(LIB)\n\
                    $(LIB): $(LIBOBJ)\n\t$(AR) cr $@ $(LIBOBJ)\n\t$(RANLIB) $@\n\
                    strlcpy.o: $(srcdir)/missing/strlcpy.c\n\t$(CC) $(CFLAGS) -o $@ -c $(srcdir)/missing/strlcpy.c\n\
                    install: $(PROG)\n\t$(INSTALL_PROGRAM) $(PROG) $(DESTDIR)$(sbindir)/$(PROG)\n\
                    clean:\n\trm -f *.o\n";
        write(&root.join("Makefile.in"), text);
        for name in ["fptype.c", "tcpdump.c", "print.c", "missing/strlcpy.c", "extra.c"] {
            write(&root.join(name), "");
        }
        let not_found = df::neg(df::Cond::truthy("ac_cv_func_strlcpy"));
        let mut state = ProjectState {
            literal_substs: IndexMap::from([("LOCALSRC".to_string(), String::new())]),
            libobj_names: IndexMap::from([("GL_COND_OBJ_STRLCPY".to_string(), "strlcpy".to_string())]),
            src_conditions: IndexMap::from([("GL_COND_OBJ_STRLCPY".to_string(), vec![not_found.clone()])]),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile(
            "",
            &root.join("Makefile.in"),
            text,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        assert_eq!(mk.libraries.keys().collect::<Vec<_>>(), ["libnetdissect_a"]);
        let library = &mk.libraries["libnetdissect_a"];
        assert_eq!(library.archive, "libnetdissect.a");
        assert_eq!(paths(&library.sources), ["print.c", "missing/strlcpy.c"]);
        assert_eq!(library.sources[1].condition.as_deref(), Some("GL_COND_OBJ_STRLCPY"));
        assert!(!library.installed);
        assert_eq!(mk.programs.keys().collect::<Vec<_>>(), ["tcpdump", "extra"]);
        let tcpdump = &mk.programs["tcpdump"];
        assert_eq!(paths(&tcpdump.sources), ["fptype.c", "tcpdump.c"]);
        assert_eq!(tcpdump.ldadd, strings(&["libnetdissect.a", "$(TERMCAP_LIB)"]));
        assert!(tcpdump.installed && !tcpdump.substituted);
        let extra = &mk.programs["extra"];
        assert_eq!(paths(&extra.sources), ["extra.c"]);
        assert_eq!(extra.ldadd, strings(&["libnetdissect.a"]));
        assert!(!extra.installed && extra.substituted);
        assert_eq!(
            notes,
            strings(&[
                "Makefile.in: @V_PCAPDEP@ is computed by configure; its contribution is left out",
                "Makefile.in: @TERMCAP_LIB@ is computed by configure; its contribution is left out",
            ])
        );
        assert_eq!(state.src_conditions["GL_COND_OBJ_STRLCPY"], vec![not_found]);
        assert_eq!(program_names(root, &set(&[])).unwrap(), set(&["tcpdump", "extra"]));
        // The shape: class 3 without targets, class 2 with them.
        assert_eq!(
            project_shape(root, &Package::new("", "")).unwrap(),
            "Project shape: autoconf with a build defined in make logic the converter does not follow (class 3): \
             Makefile.in yielded no programs or libraries. The output is the configuration (the autoconf target \
             and its headers); write the build targets by hand."
        );
        let mut package = Package::new("", "");
        package.after.push(Statement::Rule(Rule::new("cc_binary", "tcpdump")));
        assert_eq!(
            project_shape(root, &package).unwrap(),
            "Project shape: autoconf + hand-written Makefiles (class 2); the programs and libraries come from the \
             rules of Makefile.in. Check them against the Makefiles: the reader follows literal lists, not make \
             functions."
        );
    }

    /// BIND: objects and archives spelled with a substituted suffix (`context.@O@`,
    /// `libirs.@A@`), `O=lo`, `A=la` under `--with-libtool` and `O=o`, `A=a` without; a static and
    /// a libtool rule for the one library.
    /// BIND's lib/isc: a directory, an object list and a define that follow a select().
    #[test]
    fn test_makefile_in_select_valued_substitutions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let text = "CINCLUDES = -I${srcdir}/include -I${srcdir}/@THREAD_DIR@/include\n\
                    CDEFINES = -DUSE_MD5 @CRYPTO@\n\
                    MOREOBJS = @THREAD_DIR@/mutex.@O@\n\
                    OBJS = mem.@O@ @THREAD_DIR@/thread.@O@ @THREADOPTOBJS@ @SAME@ @MOREOBJS@\n\
                    LIBS = @CRYPTO_LIBS@\n\
                    .c.@O@:\n\t${CC} ${CINCLUDES} ${CDEFINES} ${CFLAGS} -c $<\n\
                    libisc.a: ${OBJS} @PICKED_ARCHIVE@\n\t${AR} ${ARFLAGS} $@ ${OBJS}\n";
        write(&root.join("Makefile.in"), text);
        for name in [
            "mem.c",
            "pthreads/thread.c",
            "pthreads/condition.c",
            "pthreads/mutex.c",
            "nothreads/thread.c",
            "same.c",
        ] {
            write(&root.join(name), "");
        }
        let arms = |on: &str, off: &str| {
            IndexMap::from([
                (":threads_enabled".to_string(), on.to_string()),
                (lower::DEFAULT_ARM.to_string(), off.to_string()),
            ])
        };
        let mut state = ProjectState {
            literal_substs: IndexMap::from([("O".to_string(), "o".to_string())]),
            subst_arms: IndexMap::from([
                ("THREAD_DIR".to_string(), arms("pthreads", "nothreads")),
                ("THREADOPTOBJS".to_string(), arms("pthreads/condition.o", "")),
                ("SAME".to_string(), arms("same.o", "same.o")),
                // The arm's value is the Makefile's own variable, which names the directory the
                // same select() picks.
                ("MOREOBJS".to_string(), arms("${MOREOBJS}", "")),
                ("PICKED_ARCHIVE".to_string(), arms("libpicked.a", "")),
                (
                    "CRYPTO".to_string(),
                    IndexMap::from([
                        (":openssl_enabled".to_string(), "-DOPENSSL".to_string()),
                        (lower::DEFAULT_ARM.to_string(), String::new()),
                    ]),
                ),
            ]),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile(
            "",
            &root.join("Makefile.in"),
            text,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        let library = &mk.libraries["libisc_a"];
        let sources: Vec<(&str, Option<&str>)> = library
            .sources
            .iter()
            .map(|s| (s.path.as_str(), s.condition.as_deref()))
            .collect();
        // What every arm agrees on is unconditional; the default arm is every other label negated.
        assert_eq!(
            sources,
            [
                ("mem.c", None),
                ("pthreads/thread.c", Some("select::threads_enabled")),
                ("nothreads/thread.c", Some("select:!:threads_enabled")),
                ("pthreads/condition.c", Some("select::threads_enabled")),
                ("same.c", None),
                ("pthreads/mutex.c", Some("select::threads_enabled")),
            ]
        );
        assert_eq!(
            mk.variables["AM_CPPFLAGS"],
            strings(&["-I${srcdir}/include", "-DUSE_MD5"])
        );
        assert_eq!(
            mk.conditional_variables["AM_CPPFLAGS"],
            [
                (
                    "-I${srcdir}/pthreads/include".to_string(),
                    "select::threads_enabled".to_string()
                ),
                (
                    "-I${srcdir}/nothreads/include".to_string(),
                    "select:!:threads_enabled".to_string()
                ),
                ("-DOPENSSL".to_string(), "select::openssl_enabled".to_string()),
            ]
        );
        // An archive a select() picks has no arm to go in; a substitution no select() sets is
        // configure's, as before.
        assert_eq!(
            notes,
            strings(&["Makefile.in: libisc.a lists prerequisites a select() picks that are not objects; left out",])
        );
    }

    /// BIND's lib/dns: headers a built tool writes are the directory's built sources.
    #[test]
    fn test_makefile_in_headers_a_rule_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let text = "OBJS = name.o\n\
                    libdns.a: ${OBJS}\n\t${AR} cr $@ ${OBJS}\n\
                    include/dns/enumtype.h: gen\n\t./gen -s ${srcdir} -t > $@ || { rm -f $@ ; exit 1; }\n\
                    code.h: gen\n\t./gen -s ${srcdir} > code.h\n\
                    pb.c pb.h: pb.proto\n\tprotoc-c pb.proto\n\
                    shipped.h: gen\n\t./gen > $@\n\
                    config.h: stamp-h\n\tcd . && ./config.status config.h\n\
                    templated.h: templated.h.in\n\t./config.status $@\n\
                    phony.h:\n";
        write(&root.join("lib/dns/Makefile.in"), text);
        for name in ["name.c", "shipped.h", "templated.h.in"] {
            write(&root.join("lib/dns").join(name), "");
        }
        let mut state = ProjectState {
            config_headers: strings(&["lib/dns/config.h"]),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile(
            "lib/dns",
            &root.join("lib/dns/Makefile.in"),
            text,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        // Not the header in the tree, configure's own, or a rule without a recipe.
        assert_eq!(
            mk.built_sources,
            [
                ("include/dns/enumtype.h".to_string(), None),
                ("code.h".to_string(), None),
                ("pb.h".to_string(), None),
            ]
        );
        assert_eq!(
            mk.recipes["include/dns/enumtype.h"],
            strings(&["./gen -s ${srcdir} -t > $@ || { rm -f $@ ; exit 1; }"])
        );
    }

    #[test]
    fn test_subst_arms() {
        let subst = |name: &str, value: &str| CheckItem::Call(Call::new("checks.AC_SUBST").arg(name).arg(value));
        let mut main = Target::new("autoconf");
        main.checks.push(subst("ELSEWHERE", "x"));
        main.selects.insert(
            "threads".to_string(),
            IndexMap::from([
                (
                    ":threads_enabled".to_string(),
                    vec![subst("DIR", "pthreads"), subst("ONE_ARM", "x"), subst("ELSEWHERE", "y")],
                ),
                (
                    lower::DEFAULT_ARM.to_string(),
                    vec![subst("DIR", "nothreads"), subst("ELSEWHERE", "z")],
                ),
            ]),
        );
        assert_eq!(
            subst_arms(&main),
            IndexMap::from([(
                "DIR".to_string(),
                IndexMap::from([
                    (":threads_enabled".to_string(), "pthreads".to_string()),
                    (lower::DEFAULT_ARM.to_string(), "nothreads".to_string()),
                ])
            )])
        );
    }

    #[test]
    fn test_makefile_in_substituted_suffixes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let text = "OBJS = context.@O@ \\\n\tresconf.@O@\nIRSLIBS = libirs.@A@\nTARGETS = timestamp tool@EXEEXT@\n\
                    all: ${TARGETS}\n\
                    version.@O@: version.c\n\t${CC} ${ALL_CFLAGS} -DLIBAGE=1 -c ${srcdir}/version.c\n\
                    libirs.@SA@: ${OBJS} version.@O@\n\t${AR} ${ARFLAGS} $@ ${OBJS} version.@O@\n\
                    libirs.la: ${OBJS} version.@O@\n\t${LIBTOOL_MODE_LINK} ${CC} -o libirs.la ${OBJS} version.@O@\n\
                    timestamp: libirs.@A@\n\ttouch timestamp\n\
                    tool@EXEEXT@: tool.@O@ other.@X@ ${IRSLIBS}\n\t${CC} ${CFLAGS} -o $@ tool.@O@ ${IRSLIBS}\n\
                    install:: timestamp\n\t${INSTALL_LIBRARY} libirs.@A@ ${DESTDIR}${libdir}\n";
        write(&root.join("Makefile.in"), text);
        for name in ["context.c", "resconf.c", "version.c", "tool.c", "other.c"] {
            write(&root.join(name), "");
        }
        let mut state = ProjectState {
            literal_substs: IndexMap::from([("SA".to_string(), "a".to_string())]),
            subst_values: IndexMap::from([
                ("O".to_string(), strings(&["lo", "o"])),
                ("A".to_string(), strings(&["la", "a"])),
                ("SA".to_string(), strings(&["a"])),
                ("X".to_string(), strings(&["o", "c"])),
            ]),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile(
            "",
            &root.join("Makefile.in"),
            text,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        // One library, the static rule's; the libtool rule is its twin.
        assert_eq!(mk.libraries.keys().collect::<Vec<_>>(), ["libirs_a"]);
        let library = &mk.libraries["libirs_a"];
        assert_eq!(library.archive, "libirs.a");
        assert_eq!(paths(&library.sources), ["context.c", "resconf.c", "version.c"]);
        assert!(library.installed);
        assert_eq!(mk.variables["libirs_a_CPPFLAGS"], strings(&["-DLIBAGE=1"]));
        let tool = &mk.programs["tool"];
        assert_eq!(paths(&tool.sources), ["tool.c"]);
        assert_eq!(tool.ldadd, strings(&["libirs.a"]));
        // `@X@` is not a suffix on every path: reported, as before.
        assert_eq!(
            notes,
            strings(&[
                "Makefile.in: @X@ is computed by configure; its contribution is left out",
                "Makefile.in: version.o's rule compiles with -DLIBAGE=1; applied to libirs.a as a whole",
            ])
        );
        assert_eq!(archive_twin("libirs.a").as_deref(), Some("libirs.la"));
        assert_eq!(archive_twin("lib/libirs.la").as_deref(), Some("lib/libirs.a"));
        assert_eq!(archive_twin("irs.so"), None);
    }

    /// BIND's `named-checkconf.@O@` rule with `-DVERSION=...`: the flag goes to the program under
    /// the name its flag variable is read by.
    #[test]
    fn test_object_rule_flags_of_a_hyphenated_program() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let text = "TARGETS = check-tool@EXEEXT@\nall: ${TARGETS}\n\
                    check-tool.@O@: check-tool.c\n\t${CC} ${ALL_CFLAGS} -DVERSION=1 -c ${srcdir}/check-tool.c\n\
                    check-tool@EXEEXT@: check-tool.@O@\n\t${CC} ${CFLAGS} -o $@ check-tool.@O@\n";
        write(&root.join("Makefile.in"), text);
        write(&root.join("check-tool.c"), "");
        let mut state = ProjectState {
            literal_substs: IndexMap::from([("O".to_string(), "o".to_string())]),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile(
            "",
            &root.join("Makefile.in"),
            text,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        assert_eq!(mk.programs.keys().collect::<Vec<_>>(), ["check_tool"]);
        assert_eq!(mk.variables["check_tool_CPPFLAGS"], strings(&["-DVERSION=1"]));
        assert!(notes.contains(
            &"Makefile.in: check-tool.o's rule compiles with -DVERSION=1; applied to check-tool as a whole".to_string()
        ));
    }

    /// BIND: `-DSYSCONFDIR=\"${sysconfdir}\"` among the compile rule's flags keeps its place
    /// for a `cppflag:` decision, and `@LINKOBJS@`, which configure sets to `${LINKOBJS}`, names
    /// the Makefile's own list.
    #[test]
    fn test_makefile_in_computed_define_and_variable_valued_subst() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let text = "sysconfdir = @sysconfdir@\nCDEFINES = -DPLAIN=1 -DSYSCONFDIR=\\\"${sysconfdir}\\\"\n\
                    ALL_CFLAGS = ${CDEFINES}\nLINKOBJS = a.@O@ b.@O@\nOBJS = main.@O@ @LINKOBJS@\n\
                    .c.@O@:\n\t${CC} ${ALL_CFLAGS} -c $<\n\
                    libx.a: ${OBJS}\n\t${AR} ${ARFLAGS} $@ ${OBJS}\n";
        write(&root.join("Makefile.in"), text);
        for name in ["main.c", "a.c", "b.c"] {
            write(&root.join(name), "");
        }
        let mut state = ProjectState {
            literal_substs: IndexMap::from([
                ("O".to_string(), "o".to_string()),
                ("LINKOBJS".to_string(), "${LINKOBJS}".to_string()),
            ]),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile(
            "",
            &root.join("Makefile.in"),
            text,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        assert_eq!(
            mk.variables["AM_CPPFLAGS"],
            strings(&["-DPLAIN=1", "-DSYSCONFDIR=\\\"@sysconfdir@\\\""])
        );
        let library = mk.libraries.values().next().unwrap();
        assert_eq!(paths(&library.sources), ["main.c", "a.c", "b.c"]);
    }

    /// BIND: `@IRS_API@` and `@MAKE_RULES@` are AC_SUBST_FILE lines, the second a file configure
    /// writes from `make/rules.in`; the programs link through its `${FINALBUILDCMD}` and `all`
    /// builds `${TARGETS}`.
    #[test]
    fn test_makefile_in_subst_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let expanded = "ac_subst_files='MAKE_RULES\nIRS_API\nDRIVER_RULES\nUNSET_RULES'\n\
                        MAKE_RULES=$TOP_BUILDDIR/make/rules\nIRS_API=\"$srcdir/lib/irs/api\"\n\
                        \tDRIVER_RULES=make/rules\n\tDRIVER_RULES=/dev/null\n";
        for name in ["make", "lib/irs", "bin"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        write(
            &root.join("make/rules.in"),
            "all: ${TARGETS}\nCC = @CC@\nALL_CFLAGS = -I${top_srcdir}/lib/irs/include ${CDEFINES}\n\
             @CO_RULE@\n\t${CC} ${ALL_CFLAGS} -c $<\n\
             NOSYMLIBS = ../lib/irs/libirs-nosymtbl.@A@\n\
             FINALBUILDCMD = if [ X = X ] ; then \\\n\t${CC} ${ALL_CFLAGS} -o $@ $${BASEOBJS} $${LIBS0} ${LIBS}; \\\n\
             \telse ${CC} -o $@tmp0 $${BASEOBJS} ${NOSYMLIBS}; mv $@tmp0 $@; fi\n",
        );
        write(&root.join("lib/irs/api"), "# ranges\nLIBINTERFACE = 161\nLIBAGE = 0\n");
        let files = subst_files(expanded, root);
        assert_eq!(
            files,
            IndexMap::from([
                ("MAKE_RULES".to_string(), "make/rules.in".to_string()),
                ("IRS_API".to_string(), "lib/irs/api".to_string()),
            ])
        );
        assert!(subst_files("no list here\n", root).is_empty());

        let text = "@IRS_API@\nIRSLIBS = ../lib/irs/libirs.@A@\nLIBS = ${IRSLIBS} @LIBS@\nCDEFINES = -DTOOL\n\
                    CFGLIBS = ../lib/cfg/libcfg.@A@\nUOBJS = unix/os.@O@\n\
                    TARGETS = tool@EXEEXT@\n@MAKE_RULES@\n@DRIVER_RULES@\n\
                    tool@EXEEXT@: tool.@O@ ${IRSLIBS} ${CFGLIBS}\n\
                    \texport BASEOBJS=\"tool.@O@ ${UOBJS}\"; \\\n\texport LIBS0=\"${CFGLIBS}\"; \\\n\t${FINALBUILDCMD}\n\
                    spare@EXEEXT@: spare.@O@\n\texport BASEOBJS=\"spare.@O@\"; \\\n\t${FINALBUILDCMD}\n";
        write(&root.join("bin/Makefile.in"), text);
        fs::create_dir_all(root.join("bin/unix")).unwrap();
        for name in ["bin/tool.c", "bin/spare.c", "bin/unix/os.c"] {
            write(&root.join(name), "");
        }
        let mut state = ProjectState {
            subst_values: IndexMap::from([
                ("O".to_string(), strings(&["lo", "o"])),
                ("A".to_string(), strings(&["la", "a"])),
                ("CO_RULE".to_string(), strings(&[".c.lo:", ".c.o:"])),
            ]),
            subst_files: files,
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile(
            "bin",
            &root.join("bin/Makefile.in"),
            text,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        assert_eq!(mk.name(), "Makefile.in");
        assert_eq!(mk.variables["LIBINTERFACE"], strings(&["161"]));
        // The compile rule's flags, its header `@CO_RULE@` read as `.c.o:`.
        assert_eq!(
            mk.variables["AM_CPPFLAGS"],
            strings(&["-I${top_srcdir}/lib/irs/include", "-DTOOL"])
        );
        assert_eq!(mk.programs.keys().collect::<Vec<_>>(), ["tool", "spare"]);
        let tool = &mk.programs["tool"];
        // The link line's objects too: `unix/os.o` is a sub-make's, not a prerequisite.
        assert_eq!(paths(&tool.sources), ["tool.c", "unix/os.c"]);
        // The link line's order (LIBS0, then LIBS), not the prerequisites'.
        assert_eq!(tool.ldadd, strings(&["../lib/cfg/libcfg.a", "../lib/irs/libirs.a"]));
        assert!(!tool.substituted);
        // `all` builds ${TARGETS}: a program outside them is a candidate only.
        assert!(mk.programs["spare"].substituted);
        // Each substitution once per Makefile, however many link lines name it.
        assert_eq!(
            notes,
            strings(&[
                "bin/Makefile.in: @CC@ is computed by configure; its contribution is left out",
                "bin/Makefile.in: @LIBS@ is computed by configure; its contribution is left out",
            ])
        );
        assert_eq!(gnulibmk::parse("").name(), "Makefile.am");
    }

    /// tftp-hpa: no Makefile.am / Makefile.in; plain Makefiles `-include ../config/MCONFIG` (an
    /// AC_CONFIG_FILES output whose MCONFIG.in gives `O = @OBJEXT@`, `X = @EXEEXT@`) and build with
    /// literal lists: `common/libcommon.a` is a library, `tftp$(X)` a program linking it through the
    /// link line's `$(TFTP_LIBS)`.
    #[test]
    fn test_plain_makefiles_including_a_configured_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            &root.join("Makefile"),
            "SUB = common tftp\nall: $(patsubst %, %.build, $(SUB))\n",
        );
        write(
            &root.join("config/MCONFIG.in"),
            "O = @OBJEXT@\nX = @EXEEXT@\nCC = @CC@\nTFTP_LIBS = ../common/libcommon.a @TFTP_LIBS@\n",
        );
        write(&root.join("MRULES"), ".c.o:\n\t$(CC) $(CFLAGS) -c $<\n");
        write(
            &root.join("common/Makefile"),
            "-include ../config/MCONFIG\ninclude ../MRULES\nOBJS = tftpsubs.$(O) signal.$(O)\nLIB = libcommon.a\n\
             all: $(LIB)\n$(LIB): $(OBJS)\n\t$(AR) $(LIB) $(OBJS)\n",
        );
        write(
            &root.join("tftp/Makefile"),
            "-include ../config/MCONFIG\ninclude ../MRULES\nOBJS = tftp.$(O) main.$(O)\nall: tftp$(X)\n\
             tftp$(X): $(OBJS) $(filter %.a,$(TFTP_LIBS))\n\t$(CC) $(CFLAGS) -o tftp$(X) $(OBJS) $(TFTP_LIBS)\n",
        );
        for name in ["common/tftpsubs.c", "common/signal.c", "tftp/tftp.c", "tftp/main.c"] {
            write(&root.join(name), "");
        }
        assert!(!includes_configured_file(&root.join("Makefile")).unwrap());
        assert!(includes_configured_file(&root.join("tftp/Makefile")).unwrap());
        assert_eq!(plain_makefile_dirs(root).unwrap(), strings(&["common", "tftp"]));
        let tree = automake_tree(root, &set(&[]), &[]).unwrap();
        assert_eq!(
            tree.iter().map(|(d, p, _)| (d.clone(), p.clone())).collect::<Vec<_>>(),
            [
                ("common".to_string(), root.join("common/Makefile")),
                ("tftp".to_string(), root.join("tftp/Makefile"))
            ]
        );
        let mut state = ProjectState {
            config_files: strings(&["config/MCONFIG"]),
            ..Default::default()
        };
        let mut notes: Vec<String> = Vec::new();
        let common = parse_tree_makefile(
            &tree[0].0,
            &tree[0].1,
            &tree[0].2,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        let library = &common.libraries["libcommon_a"];
        assert_eq!(
            (library.name.as_str(), library.archive.as_str()),
            ("libcommon_a", "libcommon.a")
        );
        assert_eq!(paths(&library.sources), ["tftpsubs.c", "signal.c"]);
        assert!(library.installed);
        assert!(common.programs.is_empty());
        let tftp = parse_tree_makefile(
            &tree[1].0,
            &tree[1].1,
            &tree[1].2,
            Some(root),
            Some(&mut state),
            Some(&mut notes),
        );
        assert!(tftp.libraries.is_empty());
        let program = &tftp.programs["tftp"];
        assert_eq!(program.name, "tftp");
        assert_eq!(paths(&program.sources), ["tftp.c", "main.c"]);
        // NOTE(port): `CC = @CC@` makes `$(CC)` on the link line a link variable, as the Python has it.
        assert_eq!(program.ldadd, strings(&["../common/libcommon.a", "$(CC)"]));
        assert!(program.installed && !program.substituted);
        assert_eq!(
            notes,
            strings(&[
                "common/Makefile: @CC@ is computed by configure; its contribution is left out",
                "tftp/Makefile: @TFTP_LIBS@ is computed by configure; its contribution is left out",
                "tftp/Makefile: @CC@ is computed by configure; its contribution is left out",
            ])
        );
        assert_eq!(
            project_shape(root, &Package::new("", "")).unwrap(),
            "Project shape: autoconf with a build defined in make logic the converter does not follow (class 3): \
             common/Makefile, tftp/Makefile yielded no programs or libraries. The output is the configuration (the \
             autoconf target and its headers); write the build targets by hand."
        );
        let mut package = Package::new("", "");
        package.after.push(Statement::Rule(Rule::new("cc_library", "x")));
        assert_eq!(
            project_shape(root, &package).unwrap(),
            "Project shape: autoconf + hand-written Makefiles (class 2); the programs and libraries come from the \
             rules of common/Makefile, tftp/Makefile. Check them against the Makefiles: the reader follows literal \
             lists, not make functions."
        );
        assert_eq!(program_names(root, &set(&[])).unwrap(), set(&["tftp/tftp"]));
        assert_eq!(program_names(root, &set(&["tftp"])).unwrap(), set(&[]));
    }

    /// readline-style rules: a convenience target repeating the archive's objects is not a program,
    /// a program `all` does not reach is a candidate, an object rule's -D options go to its owner,
    /// the suffix rule's flags to AM_CPPFLAGS, the install loops name the public headers and their
    /// includedir subdirectory, and a `.y.in` template is a substituted grammar.
    #[test]
    fn test_hand_written_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let text = "OBJECTS = readline.o tilde.o grammar.o\nSTATIC_LIBS = libreadline.a libhistory.a\n\
                    INSTALLED_HEADERS = readline.h\nPUBHDR = pcap.h missing.h\n\
                    all: static\nstatic: $(STATIC_LIBS)\n\
                    libreadline.a: $(OBJECTS)\n\t$(AR) cr $@ $(OBJECTS)\n\
                    libhistory.a: history.o\n\t$(AR) cr $@ history.o\n\
                    readline: $(OBJECTS) ./libreadline.a\n\t$(CC) -o $@ $(OBJECTS) ./libreadline.a\n\
                    rlptytest: rlptytest.o libreadline.a\n\t$(CC) -o $@ rlptytest.o libreadline.a\n\
                    tilde.o: tilde.c\n\t$(CC) $(CCFLAGS) -DREADLINE_LIBRARY -DX=1 -DREADLINE_LIBRARY -c tilde.c\n\
                    .c.o:\n\t$(CC) -c $(CCFLAGS) $<\n\
                    CCFLAGS = -I. -I$(srcdir) -DHAVE_CONFIG_H -O2 -D -I\n\
                    install: installdirs\n\tfor f in $(INSTALLED_HEADERS); do $(INSTALL_DATA) $(srcdir)/$$f \
                    $(DESTDIR)$(includedir)/readline ; done\n\
                    \tfor i in $(PUBHDR); do $(INSTALL_DATA) $(srcdir)/$$i $(DESTDIR)$(includedir)/$$i; done\n\
                    \t$(INSTALL_DATA) libreadline.a $(DESTDIR)$(libdir)/libreadline.a\n";
        write(&root.join("Makefile.in"), text);
        for name in [
            "readline.c",
            "tilde.c",
            "history.c",
            "rlptytest.c",
            "readline.h",
            "pcap.h",
            "grammar.y.in",
        ] {
            write(&root.join(name), "");
        }
        let mut notes: Vec<String> = Vec::new();
        let mk = parse_tree_makefile("", &root.join("Makefile.in"), text, Some(root), None, Some(&mut notes));
        assert_eq!(
            mk.libraries.keys().collect::<Vec<_>>(),
            ["libreadline_a", "libhistory_a"]
        );
        let readline = &mk.libraries["libreadline_a"];
        assert_eq!(paths(&readline.sources), ["readline.c", "tilde.c", "grammar.y"]);
        assert!(readline.installed);
        assert_eq!(readline.include_prefix.as_deref(), Some("readline"));
        let history = &mk.libraries["libhistory_a"];
        assert_eq!(paths(&history.sources), ["history.c"]);
        assert!(!history.installed);
        assert_eq!(history.include_prefix.as_deref(), Some("readline"));
        assert_eq!(mk.programs.keys().collect::<Vec<_>>(), ["rlptytest"]);
        let program = &mk.programs["rlptytest"];
        assert_eq!(paths(&program.sources), ["rlptytest.c"]);
        assert_eq!(program.ldadd, strings(&["libreadline.a"]));
        assert!(!program.installed && program.substituted);
        assert_eq!(
            mk.subst_templates,
            IndexMap::from([("grammar.y".to_string(), "grammar.y.in".to_string())])
        );
        assert_eq!(paths(&mk.installed_headers), ["readline.h", "pcap.h"]);
        assert_eq!(
            mk.variables["AM_CPPFLAGS"],
            strings(&["-I.", "-I$(srcdir)", "-DHAVE_CONFIG_H"])
        );
        assert_eq!(
            mk.variables["libreadline_a_CPPFLAGS"],
            strings(&["-DREADLINE_LIBRARY", "-DX=1"])
        );
        assert_eq!(
            notes,
            strings(&[
                "Makefile.in: `readline` links ./libreadline.a from the archive's own objects (a convenience target \
                 built by hand); not a program",
                "Makefile.in: tilde.o's rule compiles with -DREADLINE_LIBRARY -DX=1 -DREADLINE_LIBRARY; applied to \
                 libreadline.a as a whole",
            ])
        );
    }

    /// A tree without any Makefile is class 3 without Makefiles.
    #[test]
    fn test_project_shape_without_makefiles() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            project_shape(tmp.path(), &Package::new("", "")).unwrap(),
            "Project shape: autoconf without Makefiles (class 3): the output is the configuration only; write the \
             build targets by hand."
        );
    }

    /// The directories of AC_CONFIG_FILES' Makefiles: `output:input` split, blanks and slashes
    /// trimmed, the top level and duplicates left out.
    #[test]
    fn test_configured_makefile_dirs() {
        let state = ProjectState {
            config_files: strings(&[
                "Makefile",
                "src/Makefile",
                "doc/Makefile:doc/Makefile.in",
                " lib/sub/Makefile ",
                "src/Makefile",
                "/x/Makefile",
                "a/b.h",
                "Makefile/",
            ]),
            ..Default::default()
        };
        assert_eq!(
            configured_makefile_dirs(&state),
            strings(&["src", "doc", "lib/sub", "x"])
        );
    }

    /// `--enable-` / `--with-` from the flag's macro, or from the atom's name when unknown.
    #[test]
    fn test_option_switch() {
        let state = ProjectState {
            flags: IndexMap::from([
                ("usb".to_string(), flag("AC_ARG_ENABLE", "usb")),
                ("pcap".to_string(), flag("AC_ARG_WITH", "pcap-lib")),
            ]),
            ..Default::default()
        };
        assert_eq!(option_switch(&state, "usb"), "--enable-usb");
        assert_eq!(option_switch(&state, "pcap"), "--with-pcap-lib");
        assert_eq!(option_switch(&state, "gcc_warnings"), "--enable-gcc-warnings");
    }

    /// One `$(VAR)` and nothing else; braces and suffixes are not it.
    #[test]
    fn test_make_var_name() {
        let found: Vec<Option<String>> = ["$(FOO)", "${FOO}", "$(FOO)/x", "$(1a)", "$(_a1)"]
            .iter()
            .map(|w| make_var_name(w))
            .collect();
        assert_eq!(
            found,
            [Some("FOO".to_string()), None, None, None, Some("_a1".to_string())]
        );
    }

    /// The Makefile's variables, the package name, the literal substitutions and the install
    /// directories, eight levels deep; `${VAR}` too.
    #[test]
    fn test_expand_make_text() {
        let mk = gnulibmk::parse("pkgdatadir = $(datadir)/awk\nLOOP = $(LOOP) x\nMULTI = a b\n");
        let state = ProjectState {
            tarname: "gawk".to_string(),
            literal_substs: IndexMap::from([
                ("pkgextensiondir".to_string(), "${pkglibdir}".to_string()),
                ("SELF".to_string(), "$(SELF)".to_string()),
            ]),
            ..Default::default()
        };
        let text =
            "$(pkgdatadir)/locale $(PACKAGE) $(pkgextensiondir) $(UNKNOWN) $(MULTI) $(LOOP) $(SELF) ${pkgdatadir}";
        assert_eq!(
            expand_make_text(text, &mk, &state, 0),
            "/usr/local/share/awk/locale gawk /usr/local/lib/gawk $(UNKNOWN) a b $(LOOP) x x x x x x x x $(SELF) \
             /usr/local/share/awk"
        );
    }

    /// The unconditional literal substitutions, and every literal value by variable (strings,
    /// ints and bools as Python spells them; lists and None left out).
    #[test]
    fn test_literal_substs_and_subst_values() {
        let subst = |args: Vec<AttrValue>| {
            let mut call = Call::new("checks.AC_SUBST");
            call.args = args;
            call
        };
        let mut main = Target::new("main");
        main.checks = vec![
            CheckItem::Call(subst(vec!["A".into(), "'a'".into()])),
            CheckItem::Call(subst(vec!["B".into(), "b".into()]).kwarg("requires", vec!["x"])),
            CheckItem::Call(subst(vec!["C".into(), "c".into()]).kwarg("condition", "x")),
            CheckItem::Call(subst(vec!["D".into()]).kwarg("if_true", "yes").kwarg("if_false", 0i64)),
            CheckItem::Call(subst(vec!["E".into(), 3i64.into()])),
            CheckItem::Call(subst(vec!["F".into(), true.into()])),
            CheckItem::Call(subst(vec!["A".into(), "'a'".into()])),
            CheckItem::Call(Call::new("checks.AC_DEFINE").arg("G").arg("g")),
            CheckItem::Call(subst(vec!["H".into()]).kwarg("if_true", AttrValue::None)),
            CheckItem::Call(subst(vec!["I".into(), vec!["x"].into()])),
        ];
        main.arm("@platforms//os:linux", Some("@platforms//os:"))
            .push(CheckItem::Call(subst(vec!["A".into(), "linux".into()])));
        assert_eq!(
            literal_substs(&main),
            IndexMap::from([("A".to_string(), "a".to_string())])
        );
        assert_eq!(
            subst_values(&main),
            IndexMap::from([
                ("A".to_string(), strings(&["'a'", "linux"])),
                ("B".to_string(), strings(&["b"])),
                ("C".to_string(), strings(&["c"])),
                ("D".to_string(), strings(&["yes", "0"])),
                ("E".to_string(), strings(&["3"])),
                ("F".to_string(), strings(&["True"])),
            ])
        );
    }

    /// Single quotes are dropped, double quotes dropped with their escapes undone; a lone quote
    /// or an unmatched pair is kept.
    #[test]
    fn test_shell_unquote() {
        let cases = [
            ("'\"x\"'", "\"x\""),
            ("\"\\\"x\\\"\"", "\"x\""),
            ("'", "'"),
            ("''", ""),
            ("x", "x"),
            ("'a\"", "'a\""),
            ("\"a\\\"b\\\"c\"", "a\"b\"c"),
        ];
        for (text, expected) in cases {
            assert_eq!(shell_unquote(text), expected, "{text:?}");
        }
    }

    /// Variables spell out through four levels; `${A}` and unknown names stay as written.
    #[test]
    fn test_expand_make_vars() {
        let mk = gnulibmk::parse("LDADD = $(A) -lm\nA = $(B) a\nB = $(C)\nC = $(D)\nD = $(E)\nE = deep\n");
        assert_eq!(
            expand_make_vars(&strings(&["$(LDADD)", "${A}", "$(NONE)", "x"]), &mk, 0),
            strings(&["$(D)", "a", "-lm", "${A}", "$(NONE)", "x"])
        );
    }
}
