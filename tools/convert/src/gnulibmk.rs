//! Parse the automake fragments a gnulib project ships: lib/gnulib.mk and
//! Makefile.am.
//!
//! Only the shapes gnulib-tool and ordinary GNU packages produce are
//! understood: `VAR = ...` / `VAR += ...` with `\` continuations, `if COND` /
//! `else` / `endif`, rules `target: deps` with tab-indented recipes, and
//! `## begin gnulib module X` / `## end` markers.  The result says which
//! sources are compiled unconditionally, which only under an automake
//! conditional, and which headers are generated from `*.in.h` templates (and
//! under which `GL_GENERATE_*` conditional).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

static MODULE_BEGIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^## begin gnulib module (\S+)").expect("a valid pattern"));
static MODULE_END_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^## end\s+gnulib module").expect("a valid pattern"));
static ASSIGN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z_][A-Za-z0-9_]*)\s*(\+?=)\s*(.*)$").expect("a valid pattern"));
static RULE_RE: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| fancy_regex::Regex::new(r"^([^\s:=#][^:=#]*?)\s*:(?!=)\s*(.*)$").expect("a valid pattern"));
static IF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^if\s+(!?)\s*([A-Za-z_][A-Za-z0-9_]*)\s*$").expect("a valid pattern"));
// Automake lets `else` and `endif` repeat the condition (`endif COND_X`, `else !COND_X`);
// grub's gentpl-generated Makefile.util.am closes every block that way.
static ELSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^else(?:\s+!?\s*[A-Za-z_][A-Za-z0-9_]*)?\s*$").expect("a valid pattern"));
static ENDIF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^endif(?:\s+!?\s*[A-Za-z_][A-Za-z0-9_]*)?\s*$").expect("a valid pattern"));
// `bin_PROGRAMS`, `lib_LTLIBRARIES`, `pkgextension_LTLIBRARIES`...: every
// installed or convenience target; `check_` (tests) and `EXTRA_` (built only
// when another variable names them) are not targets of the build.
static TARGET_VAR_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"^(?!EXTRA_|check_)[a-z][A-Za-z0-9_]*_(PROGRAMS|LIBRARIES|LTLIBRARIES)$")
        .expect("a valid pattern")
});
// `bin_PROGRAMS = @bin_PROGRAMS@`: configure computes the list (coreutils); automake
// requires every candidate to be in `EXTRA_PROGRAMS` ("Conditional compilation of programs").
static SUBST_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@([A-Za-z_][A-Za-z0-9_]*)@$").expect("a valid pattern"));
// `$(YACC)`, `$(LEX)`, libpcap's `$(BISON_BYACC)`, or the tool by name.
static GENERATOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\(\w*(?:YACC|LEX|BISON|FLEX)\w*\)$|(?:^|/)(?:bison|flex|yacc|lex)$").expect("a valid pattern")
});
/// The extensions yacc / bison grammars come in.
pub const YACC_SUFFIXES: [&str; 5] = [".y", ".yy", ".y++", ".yxx", ".ypp"];
/// The extensions lex / flex scanners come in.
pub const LEX_SUFFIXES: [&str; 5] = [".l", ".ll", ".l++", ".lxx", ".lpp"];

// automake's `include`, GNU make's `-include` / `sinclude` (tftp-hpa's `-include ../config/MCONFIG`).
static INCLUDE_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^-?s?include\s+(\S+)[ \t]*$").expect("a valid pattern"));

static NON_CANON_CHAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_]").expect("a valid pattern"));
static CANONICAL_CHAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_@]").expect("a valid pattern"));
static SRCDIR_INPUT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\(srcdir\)/([A-Za-z0-9_./-]+)").expect("a valid pattern"));
static SRCDIR_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\$\((?:top_)?srcdir\)/").expect("a valid pattern"));
static HEADERS_VAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:nobase_|dist_|nodist_)*([A-Za-z][A-Za-z0-9_]*?)_HEADERS$").expect("a valid pattern")
});
static SOURCES_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(EXTRA_|nodist_|dist_)?([A-Za-z0-9_@]+?)_SOURCES$").expect("a valid pattern"));
static LDADD_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z0-9_@]+?)_(LDADD|LIBADD)$").expect("a valid pattern"));
static EXTENSION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.[^./]*$").expect("a valid pattern"));
static MV_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^mv(?: -f)? \$@-t \$@$").expect("a valid pattern"));
static NON_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9]").expect("a valid pattern"));

/// A file's text as Python's `read_text(encoding="utf-8", errors="replace")` returns it: invalid
/// UTF-8 replaced, and the universal-newline translation of `\r\n` and `\r` to `\n`.
fn read_text(path: &Path) -> io::Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n"))
}

/// A Makefile.am with its automake `include` fragments inlined.
///
/// `include src/Makemodule.am` (nvc), `include Makefile.inc` (libssh2) and
/// `include $(top_srcdir)/...` splice another file into the Makefile.am at
/// automake time; a fragment's `%reldir%` / `%D%` is its directory relative
/// to the Makefile.am's and `%canon_reldir%` / `%C%` the same with the
/// characters automake canonicalizes.  A plain path is tried relative to the
/// including file, then to the Makefile.am; an unresolved include is left as
/// it is.  `top` is the project root (`$(top_srcdir)`).
pub fn read_makefile(makefile: &Path, top: &Path, depth: usize) -> io::Result<String> {
    let text = read_text(makefile)?;
    let parent = makefile.parent().unwrap_or(Path::new(""));
    inline_includes(&text, parent, parent, top, depth)
}

/// The `include` target resolved to a file, or None when it is not one the reader can find.
fn resolve_include(target: &str, here: &Path, makefile_dir: &Path, top: &Path) -> Option<PathBuf> {
    for (variable, base) in [
        ("$(top_srcdir)/", top),
        ("$(top_builddir)/", top),
        ("$(srcdir)/", makefile_dir),
        ("$(builddir)/", makefile_dir),
    ] {
        if let Some(rest) = target.strip_prefix(variable) {
            let candidate = base.join(rest);
            return if candidate.is_file() { Some(candidate) } else { None };
        }
    }
    if target.contains("$(") {
        return None;
    }
    for base in [here, makefile_dir] {
        if base.join(target).is_file() {
            return Some(base.join(target));
        }
    }
    // A file configure writes (`config/MCONFIG` from AC_CONFIG_FILES): its template, whose `@VAR@`
    // references the reader resolves as it does a Makefile.in's.
    for base in [here, makefile_dir] {
        let template = base.join(format!("{target}.in"));
        if template.is_file() {
            return Some(template);
        }
    }
    None
}

/// A file system path as the posix-string helpers below read it: on Windows the separators are
/// forward slashes (the Python replaces `os.sep` after `os.path.relpath`), a drive letter stays
/// as the first component.
fn slashed(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_string()
    }
}

/// Whether a (slashed) path is absolute: a leading slash, or a drive letter on Windows.
fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/') || (cfg!(windows) && bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'/')
}

/// `posixpath.normpath`: `.` and `..` segments and repeated slashes collapsed lexically.
fn normpath(path: &str) -> String {
    let path = &slashed(path);
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial_slashes == 0 && comps.is_empty()) || comps.last() == Some(&"..") {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = format!("{}{}", "/".repeat(initial_slashes), comps.join("/"));
    if joined.is_empty() { ".".to_string() } else { joined }
}

/// `os.path.abspath` on a posix path string.
fn abspath(path: &str) -> io::Result<String> {
    let path = &slashed(path);
    if is_absolute(path) {
        return Ok(normpath(path));
    }
    let cwd = std::env::current_dir()?;
    let cwd = slashed(&cwd.to_string_lossy());
    let joined = if cwd.ends_with('/') {
        format!("{cwd}{path}")
    } else {
        format!("{cwd}/{path}")
    };
    Ok(normpath(&joined))
}

/// `os.path.relpath(path, start)` on posix path strings.
fn relpath(path: &str, start: &str) -> io::Result<String> {
    let start_abs = abspath(start)?;
    let path_abs = abspath(path)?;
    let start_list: Vec<&str> = start_abs.split('/').filter(|x| !x.is_empty()).collect();
    let path_list: Vec<&str> = path_abs.split('/').filter(|x| !x.is_empty()).collect();
    let common = start_list.iter().zip(&path_list).take_while(|(a, b)| a == b).count();
    let mut rel: Vec<&str> = vec![".."; start_list.len() - common];
    rel.extend(&path_list[common..]);
    if rel.is_empty() {
        return Ok(".".to_string());
    }
    Ok(rel.join("/"))
}

fn inline_includes(text: &str, here: &Path, makefile_dir: &Path, top: &Path, depth: usize) -> io::Result<String> {
    if depth > 8 {
        return Ok(text.to_string());
    }
    // An I/O failure inside the substitution is kept and raised after it, as the Python's
    // exception would propagate out of `re.sub`.
    let mut failure: Option<io::Error> = None;
    let spliced = INCLUDE_LINE_RE.replace_all(text, |m: &regex::Captures| {
        let target = &m[1];
        let Some(file) = resolve_include(target, here, makefile_dir, top) else {
            return m[0].to_string();
        };
        match splice(target, &file, makefile_dir, top, depth) {
            Ok(replacement) => replacement,
            Err(error) => {
                if failure.is_none() {
                    failure = Some(error);
                }
                m[0].to_string()
            }
        }
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(spliced.into_owned()),
    }
}

/// The text an `include` line becomes: a marker comment and the fragment, its own directory
/// tokens resolved and its includes inlined in turn.
fn splice(target: &str, file: &Path, makefile_dir: &Path, top: &Path, depth: usize) -> io::Result<String> {
    let file_dir = file.parent().unwrap_or(Path::new(""));
    let rel = relpath(&file_dir.to_string_lossy(), &makefile_dir.to_string_lossy())?;
    let rel = if rel == "." { String::new() } else { rel };
    let canon = NON_CANON_CHAR_RE.replace_all(&rel, "_").into_owned();
    let mut body = read_text(file)?;
    // The fragment's own tokens first, so that an include it makes through them
    // (newlib's libc/Makefile.inc: `include %D%/argz/Makefile.inc`) names a real path.
    let prefix = if rel.is_empty() {
        String::new()
    } else {
        format!("{rel}/")
    };
    for token in ["%reldir%/", "%D%/"] {
        body = body.replace(token, &prefix);
    }
    let dir = if rel.is_empty() { "." } else { rel.as_str() };
    for token in ["%reldir%", "%D%"] {
        body = body.replace(token, dir);
    }
    for token in ["%canon_reldir%", "%C%"] {
        body = body.replace(token, &canon);
    }
    let body = inline_includes(&body, file_dir, makefile_dir, top, depth + 1)?;
    Ok(format!("# include {target}\n{body}\n"))
}

/// A header a recipe writes with `echo` lines (gnulib's libgmp-mpz: `lib/gmp.h` wrapping
/// mini-gmp.h or gmp/gmp.h), under the automake conditionals of its rule.
#[derive(Debug, Clone, PartialEq)]
pub struct EchoHeader {
    /// E.g. "gmp.h", relative to the Makefile's directory as the rule names it.
    pub out: String,
    /// The header's text, one entry per echo.
    pub lines: Vec<String>,
    /// "GL_GENERATE_GMP_H && GL_GENERATE_MINI_GMP_H".
    pub condition: Option<String>,
    /// The gnulib module whose `## begin` block the rule is in, if any.
    pub module: Option<String>,
}

/// A source file a target lists.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// As the Makefile names it, relative to the Makefile's directory.
    pub path: String,
    /// Automake conditional (None: always).
    pub condition: Option<String>,
    /// The gnulib module whose `## begin` block lists it, if any.
    pub module: Option<String>,
    /// EXTRA_*_SOURCES: compiled only via AC_LIBOBJ / gl_LIBOBJS.
    pub extra: bool,
}

/// A wrapper header generated from an `.in.h` template.
#[derive(Debug, Clone, PartialEq)]
pub struct GeneratedHeader {
    /// E.g. "sys/stat.h".
    pub out: String,
    /// E.g. "sys_stat.in.h".
    pub template: String,
    /// E.g. "GL_GENERATE_ALLOCA_H".
    pub condition: Option<String>,
    /// Other plain-file prerequisites (assert.h uses verify.h).
    pub extra_inputs: Vec<String>,
    /// The gnulib module whose `## begin` block the rule is in, if any.
    pub module: Option<String>,
}

/// A program a `*_PROGRAMS` variable declares.
#[derive(Debug, Clone, PartialEq)]
pub struct Program {
    /// As listed in `*_PROGRAMS` (`gzip`, `src/grep`).
    pub name: String,
    /// Its `_SOURCES` (and `EXTRA_*_SOURCES`, tagged `extra`).
    pub sources: Vec<Source>,
    /// As written: libver.a, $(CLOCK_TIME_LIB).
    pub ldadd: Vec<String>,
    /// An `EXTRA_PROGRAMS` candidate: built only when configure's value of a substituted
    /// `*_PROGRAMS` variable (`bin_PROGRAMS = @bin_PROGRAMS@`) names it.  Also a Makefile.in rule
    /// `all` does not reach (readline's rlptytest): built only when a `program:` decision says.
    pub substituted: bool,
    /// No `_SOURCES` variable: the source is automake's default, the program's name with its
    /// extension replaced by `.c` (`src/hostid` -> `src/hostid.c`, `src/libstdbuf.so` -> `src/libstdbuf.c`).
    pub default_sources: bool,
    /// `bin_` / `sbin_` / `libexec_` ... rather than `noinst_`: a program `make install` ships, public
    /// in the generated module; a `noinst_` helper stays the module's own.
    pub installed: bool,
}

/// A library a `*_LIBRARIES` / `*_LTLIBRARIES` variable declares.
#[derive(Debug, Clone, PartialEq)]
pub struct Library {
    /// Automake canonical name, e.g. "libgzip_a".
    pub name: String,
    /// E.g. "libgzip.a".
    pub archive: String,
    /// Its `_SOURCES` (and `EXTRA_*_SOURCES`, tagged `extra`).
    pub sources: Vec<Source>,
    /// Its unconditional `_LIBADD` words, as written.
    pub libadd: Vec<String>,
    /// lib_ / pkglib_ ... rather than noinst_: a shared library when libtool builds it.
    pub installed: bool,
    /// The subdirectory of `$(includedir)` the headers are installed in (readline's
    /// `$(includedir)/readline`): consumers include them as `<readline/readline.h>`.
    pub include_prefix: Option<String>,
}

/// What a Makefile.am or gnulib.mk fragment declares.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Makefile {
    /// The file's name (`Makefile.in`, `Makefile`); empty for a Makefile.am or a fragment.
    pub file_name: String,
    /// Automake canonical name -> library.
    pub libraries: IndexMap<String, Library>,
    /// Automake canonical name -> program.
    pub programs: IndexMap<String, Program>,
    /// Sources config.status writes from a template (libpcap's `grammar.y` from `grammar.y.in`): source -> template.
    pub subst_templates: IndexMap<String, String>,
    /// `*_PROGRAMS` / `*_LIBRARIES` variables whose value is a configure substitution
    /// (`bin_PROGRAMS = @bin_PROGRAMS@`): variable -> substitution name.
    pub substituted_targets: IndexMap<String, String>,
    /// The wrapper headers generated from `.in.h` templates (`stdio.h: stdio.in.h`).
    pub headers: Vec<GeneratedHeader>,
    /// The headers written by echo recipes.
    pub echo_headers: Vec<EchoHeader>,
    /// BUILT_SOURCES as (name, condition).
    pub built_sources: Vec<(String, Option<String>)>,
    /// `include_HEADERS`, `nobase_pkginclude_HEADERS`, ...: the headers automake installs (the
    /// library's public interface).
    pub installed_headers: Vec<Source>,
    /// `noinst_HEADERS`: the headers automake does not install.
    pub private_headers: Vec<Source>,
    /// Every automake conditional an `if` names.
    pub conditionals: IndexSet<String>,
    /// Last unconditional value.
    pub variables: IndexMap<String, Vec<String>>,
    /// Words added to a variable inside `if COND` blocks (`AM_CPPFLAGS += -DENABLE_MERGE`
    /// under `if ENABLE_MERGE`): variable -> [(word, condition)].
    pub conditional_variables: IndexMap<String, Vec<(String, String)>>,
    /// Options a hand-written rule passes to yacc or lex for one source
    /// (`$(YACC) -o $@ -p zz $<`), besides AM_YFLAGS and <target>_YFLAGS.
    pub generator_flags: IndexMap<String, Vec<String>>,
    /// SUBDIRS, conditional ones included.
    pub subdirs: Vec<String>,
    /// Rule target -> its recipe lines.
    pub recipes: IndexMap<String, Vec<String>>,
    /// Rule target -> its prerequisites, as written.
    pub rules: IndexMap<String, Vec<String>>,
    /// What the parser left out, for the report.
    pub notes: Vec<String>,
}

impl Makefile {
    /// The name the notes and decisions give the file: its own, `Makefile.am` when it has none.
    pub fn name(&self) -> &str {
        if self.file_name.is_empty() {
            "Makefile.am"
        } else {
            &self.file_name
        }
    }
}

/// Join `\` continuations; the logical lines.
fn logical_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pending = String::new();
    for raw in text.replace("\r\n", "\n").split('\n') {
        let mut raw = raw.to_string();
        if !pending.is_empty() {
            raw = format!("{pending}{}", raw.trim_start());
            pending.clear();
        }
        if let Some(head) = raw.strip_suffix('\\') {
            pending = format!("{head} ");
            continue;
        }
        lines.push(raw);
    }
    if !pending.is_empty() {
        lines.push(pending);
    }
    lines
}

fn canonical(name: &str) -> String {
    CANONICAL_CHAR_RE.replace_all(name, "_").into_owned()
}

/// `str.split()`: the whitespace-separated words.
fn words_of(value: &str) -> Vec<String> {
    value.split_whitespace().map(str::to_string).collect()
}

/// The automake conditional in effect: the active names joined with ` && `, None outside any.
fn condition(stack: &[Option<String>]) -> Option<String> {
    let active: Vec<&str> = stack.iter().flatten().map(String::as_str).collect();
    if active.is_empty() {
        None
    } else {
        Some(active.join(" && "))
    }
}

/// Whether `var` names an installed or convenience target list (`bin_PROGRAMS`, `lib_LTLIBRARIES`).
fn is_target_var(var: &str) -> bool {
    // NOTE(port): fancy_regex gives up past its backtrack limit where Python's `re` runs on; the
    // pattern is linear on a variable name, so the limit is never met.
    TARGET_VAR_RE.is_match(var).unwrap_or(false)
}

/// `$(API_TEST_PROGS)` in a target list: the variable's words (pkgconf).
fn target_names(
    mk: &mut Makefile,
    seen_vars: &IndexMap<String, Vec<String>>,
    kind_var: &str,
    words: &[String],
    depth: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in words {
        let name = VARIABLE_REF_RE.captures(word).map(|m| m[1].to_string());
        match name {
            None => out.push(word.clone()),
            Some(name) if seen_vars.contains_key(&name) && depth < 5 => {
                out.extend(target_names(mk, seen_vars, kind_var, &seen_vars[&name], depth + 1));
            }
            Some(_) => mk.notes.push(format!(
                "{kind_var}: {word} is a variable the Makefile does not define; left out"
            )),
        }
    }
    out
}

/// Declare the programs or libraries `kind_var` lists.
fn declare(
    mk: &mut Makefile,
    seen_vars: &IndexMap<String, Vec<String>>,
    kind_var: &str,
    names: &[String],
    substituted: bool,
) {
    for name in target_names(mk, seen_vars, kind_var, names, 0) {
        if let Some(subst) = SUBST_WORD_RE.captures(&name) {
            mk.substituted_targets
                .insert(kind_var.to_string(), subst[1].to_string());
            continue;
        }
        let canonical = canonical(&name);
        if kind_var.ends_with("LIBRARIES") || kind_var.ends_with("LTLIBRARIES") {
            mk.libraries.entry(canonical.clone()).or_insert_with(|| Library {
                name: canonical,
                archive: name,
                sources: Vec::new(),
                libadd: Vec::new(),
                installed: !kind_var.starts_with("noinst_"),
                include_prefix: None,
            });
        } else if kind_var.ends_with("PROGRAMS") {
            mk.programs.entry(canonical).or_insert_with(|| Program {
                name,
                sources: Vec::new(),
                ldadd: Vec::new(),
                substituted,
                default_sources: false,
                installed: !kind_var.starts_with("noinst_"),
            });
        }
    }
}

/// The `EXTRA_*` candidates of every substituted target variable.
fn declare_candidates(mk: &mut Makefile, seen_vars: &IndexMap<String, Vec<String>>) {
    let kind_vars: Vec<String> = mk.substituted_targets.keys().cloned().collect();
    for kind_var in kind_vars {
        let primary = kind_var
            .rsplit_once('_')
            .map(|(_, primary)| primary)
            .expect("a target variable has a primary after an underscore");
        let extra_var = format!("EXTRA_{primary}");
        let names = seen_vars.get(&extra_var).cloned().unwrap_or_default();
        declare(mk, seen_vars, &extra_var, &names, true);
    }
}

/// Parse a Makefile.am or gnulib.mk fragment line by line: the declared programs and libraries
/// with their sources (conditional ones tagged with the automake conditional in effect), LDADD /
/// LIBADD, BUILT_SOURCES, the `foo.h: foo.in.h` wrapper-header rules with their conditions,
/// SUBDIRS, the variables' last unconditional values, every rule's recipe lines, and the options
/// of yacc / lex recipes. `$(var)` references in source lists are expanded at the end, since
/// make evaluates them late.
pub fn parse(text: &str) -> Makefile {
    let mut mk = Makefile::default();
    let mut module: Option<String> = None;
    // Current conditionals (`!NAME` for a negation; None for nested ones not named).
    let mut stack: Vec<Option<String>> = Vec::new();
    let mut current_rule: Option<(String, Vec<String>)> = None;

    // Unconditional assignments, in file order.
    let mut seen_vars: IndexMap<String, Vec<String>> = IndexMap::new();
    // Targets with a `_SOURCES` variable, even an empty one.
    let mut declared_sources: IndexSet<String> = IndexSet::new();

    let lines = logical_lines(text);

    // Targets first: automake does not care whether `libfoo_a_SOURCES` comes
    // before or after `lib_LIBRARIES = libfoo.a` (libssh2's src/Makefile.am
    // lists the sources, through an included fragment, above the declaration).
    for line in &lines {
        let Some(assign) = ASSIGN_RE.captures(line.trim()) else {
            continue;
        };
        let (var, op, value) = (&assign[1], &assign[2], &assign[3]);
        if op == "=" {
            seen_vars.insert(var.to_string(), words_of(value));
        } else {
            seen_vars.entry(var.to_string()).or_default().extend(words_of(value));
        }
        if is_target_var(var) {
            declare(&mut mk, &seen_vars, var, &words_of(value), false);
        }
    }
    declare_candidates(&mut mk, &seen_vars);

    // A `.h` rule whose recipe so far is only echo lines.
    let mut echo_rule: Option<EchoHeader> = None;
    for line in &lines {
        if line.starts_with('\t') {
            if let Some((target, deps)) = current_rule.as_mut() {
                mk.recipes
                    .entry(target.clone())
                    .or_default()
                    .push(line.trim().to_string());
                if let Some(rule) = echo_rule.take() {
                    echo_rule = echo_step(&mut mk, rule, line.trim());
                }
                // Recipes that read a second template file (assert.h splices verify.h).
                for extra in SRCDIR_INPUT_RE.captures_iter(line) {
                    let extra = &extra[1];
                    if !deps.iter().any(|d| d == extra) && extra != target {
                        deps.push(extra.to_string());
                    }
                }
                if let Some(first) = deps.first()
                    && YACC_SUFFIXES
                        .iter()
                        .chain(&LEX_SUFFIXES)
                        .any(|suffix| first.ends_with(suffix))
                    && let Some(flags) = generator_flags(line)
                {
                    mk.generator_flags
                        .insert(SRCDIR_PREFIX_RE.replace(first, "").into_owned(), flags);
                }
            }
            continue;
        }
        let stripped = line.trim();
        if let Some(begin) = MODULE_BEGIN_RE.captures(stripped) {
            module = Some(begin[1].to_string());
            continue;
        }
        if MODULE_END_RE.is_match(stripped) {
            module = None;
            continue;
        }
        if stripped.is_empty() || stripped.starts_with('#') {
            current_rule = None;
            continue;
        }
        if let Some(if_match) = IF_RE.captures(stripped) {
            let name = &if_match[2];
            mk.conditionals.insert(name.to_string());
            // `if !COND` and the `else` branch: the negation, `!COND` (make's `src/posixos.c`
            // under `else` of `if WINDOWSENV` is for every other platform).
            stack.push(Some(if if_match[1].is_empty() {
                name.to_string()
            } else {
                format!("!{name}")
            }));
            continue;
        }
        if ELSE_RE.is_match(stripped) {
            if let Some(top) = stack.pop() {
                stack.push(top.map(|top| match top.strip_prefix('!') {
                    Some(name) => name.to_string(),
                    None => format!("!{top}"),
                }));
            }
            continue;
        }
        if ENDIF_RE.is_match(stripped) {
            stack.pop();
            continue;
        }
        if let Some(assign) = ASSIGN_RE.captures(stripped) {
            current_rule = None;
            let (var, op, value) = (&assign[1], &assign[2], &assign[3]);
            let words = words_of(value);
            let cond = condition(&stack);
            match &cond {
                None => {
                    if op == "=" {
                        mk.variables.insert(var.to_string(), words.clone());
                    } else {
                        mk.variables
                            .entry(var.to_string())
                            .or_default()
                            .extend(words.iter().cloned());
                    }
                }
                Some(cond) => mk
                    .conditional_variables
                    .entry(var.to_string())
                    .or_default()
                    .extend(words.iter().map(|w| (w.clone(), cond.clone()))),
            }
            if var == "SUBDIRS" {
                for w in &words {
                    if !mk.subdirs.contains(w) {
                        mk.subdirs.push(w.clone());
                    }
                }
            }
            if is_target_var(var) {
                declare(&mut mk, &seen_vars, var, &words, false);
                continue;
            }
            if var == "BUILT_SOURCES" {
                mk.built_sources.extend(words.iter().map(|w| (w.clone(), cond.clone())));
                continue;
            }
            if let Some(headers_match) = HEADERS_VAR_RE.captures(var) {
                let where_ = &headers_match[1];
                let bucket = if ["noinst", "check", "EXTRA"].contains(&where_) {
                    &mut mk.private_headers
                } else {
                    &mut mk.installed_headers
                };
                bucket.extend(words.iter().map(|w| Source {
                    path: w.clone(),
                    condition: cond.clone(),
                    module: module.clone(),
                    extra: false,
                }));
                continue;
            }
            if let Some(source_match) = SOURCES_VAR_RE.captures(var) {
                let prefix = source_match.get(1).map(|m| m.as_str());
                let owner = &source_match[2];
                declared_sources.insert(owner.to_string());
                let sources: Vec<Source> = words
                    .iter()
                    .map(|w| Source {
                        path: w.clone(),
                        condition: cond.clone(),
                        module: module.clone(),
                        extra: prefix == Some("EXTRA_"),
                    })
                    .collect();
                if let Some(library) = mk.libraries.get_mut(owner) {
                    library.sources.extend(sources);
                } else if let Some(program) = mk.programs.get_mut(owner) {
                    program.sources.extend(sources);
                } else {
                    mk.notes.push(format!("{var}: sources of an undeclared target"));
                }
                continue;
            }
            if let Some(ldadd_match) = LDADD_VAR_RE.captures(var) {
                let owner = &ldadd_match[1];
                if cond.is_some() {
                    continue; // kept in `conditional_variables`: the target resolves the arm
                }
                if let Some(program) = mk.programs.get_mut(owner) {
                    program.ldadd.extend(words);
                } else if let Some(library) = mk.libraries.get_mut(owner) {
                    library.libadd.extend(words);
                }
                continue;
            }
            continue;
        }
        // NOTE(port): fancy_regex gives up past its backtrack limit where Python's `re` runs on;
        // the pattern is linear in the line, so a Makefile line never meets the limit.
        if let Some(rule) = RULE_RE.captures(stripped).ok().flatten() {
            // `$(srcdir)/awkgram.c: awkgram.y`: a rule for a shipped generated file.
            let target = SRCDIR_PREFIX_RE.replace(rule[1].trim(), "").into_owned();
            let deps = words_of(&rule[2]);
            // `$(PROG): $(OBJ)` (a hand-written Makefile.in) is a rule too; only
            // the wrapper-header recognition below wants a plain file name.
            mk.rules.entry(target.clone()).or_insert_with(|| deps.clone());
            // `stdio.h: stdio.in.h`, and `malloc/scratch_buffer.gl.h: malloc/scratch_buffer.h`
            // (a glibc header rewritten by sed; the BCR patch overlay renders it as a template;
            // `malloc/dynarray-skeleton.gl.h` is rewritten from the `.c` of the same name).
            if let Some(first) = deps.first()
                && !target.starts_with("$(")
                && target.ends_with(".h")
                && (first.ends_with(".in.h")
                    || (target.ends_with(".gl.h") && (first.ends_with(".h") || first.ends_with(".c"))))
            {
                // The other file inputs (`verify.h`; `lib/verify.h` in a non-recursive gnulib.mk,
                // which `strip_directory` cuts like every other path), not `$(top_builddir)/config.status`.
                let plain: Vec<String> = deps[1..].iter().filter(|d| !d.starts_with("$(")).cloned().collect();
                mk.headers.push(GeneratedHeader {
                    out: target.clone(),
                    template: first.clone(),
                    condition: condition(&stack),
                    extra_inputs: plain,
                    module: module.clone(),
                });
            }
            // `lib/gmp.h: $(top_builddir)/config.status` with an echo recipe: candidate.
            echo_rule =
                if !target.starts_with("$(") && target.ends_with(".h") && !deps.iter().any(|d| d.ends_with(".in.h")) {
                    Some(EchoHeader {
                        out: target.clone(),
                        lines: Vec::new(),
                        condition: condition(&stack),
                        module: module.clone(),
                    })
                } else {
                    None
                };
            current_rule = Some((target, deps));
            continue;
        }
        current_rule = None;
        echo_rule = None;
    }
    // `gawk_SOURCES = $(base_sources)`: sources named through variables.
    let variables = mk.variables.clone();
    let expand = |sources: &mut Vec<Source>| {
        let expanded: Vec<Source> = sources
            .iter()
            .flat_map(|s| {
                let paths = if s.path.starts_with("$(") {
                    expand_variables(std::slice::from_ref(&s.path), &variables, 0)
                } else {
                    vec![s.path.clone()]
                };
                paths
                    .into_iter()
                    .map(|path| Source {
                        path,
                        condition: s.condition.clone(),
                        module: s.module.clone(),
                        extra: s.extra,
                    })
                    .collect::<Vec<Source>>()
            })
            .collect();
        *sources = expanded;
    };
    for program in mk.programs.values_mut() {
        expand(&mut program.sources);
    }
    for library in mk.libraries.values_mut() {
        expand(&mut library.sources);
    }
    // Automake's default `_SOURCES`: the target's name with its extension replaced by `.c`
    // (coreutils declares none for most of its programs).
    for (canonical, program) in mk.programs.iter_mut() {
        if !declared_sources.contains(canonical) && program.sources.is_empty() {
            program.sources.push(Source {
                path: format!("{}.c", EXTENSION_RE.replace(&program.name, "")),
                condition: None,
                module: None,
                extra: false,
            });
            program.default_sources = true;
        }
    }
    mk
}

/// A gnulib.mk written for a non-recursive Makefile.am (sed: `lib_libsed_a_SOURCES += lib/x.c`)
/// names every file with its directory; strip it so the fragment reads like one of its own
/// directory.  True when the paths carried it.
pub fn strip_directory(mk: &mut Makefile, directory: &str) -> bool {
    let prefix = format!("{}/", directory.trim_end_matches('/'));
    let paths: Vec<&str> = mk
        .libraries
        .values()
        .flat_map(|lib| lib.sources.iter().map(|s| s.path.as_str()))
        .chain(
            mk.programs
                .values()
                .flat_map(|p| p.sources.iter().map(|s| s.path.as_str())),
        )
        .collect();
    if paths.is_empty() || paths.iter().filter(|p| p.starts_with(&prefix)).count() * 2 <= paths.len() {
        return false;
    }

    let cut = |path: &str| -> String { path.strip_prefix(&prefix).unwrap_or(path).to_string() };

    for library in mk.libraries.values_mut() {
        for source in &mut library.sources {
            source.path = cut(&source.path);
        }
    }
    for program in mk.programs.values_mut() {
        for source in &mut program.sources {
            source.path = cut(&source.path);
        }
    }
    for library in mk.libraries.values_mut() {
        library.archive = cut(&library.archive);
    }
    for source in mk.installed_headers.iter_mut().chain(mk.private_headers.iter_mut()) {
        source.path = cut(&source.path);
    }
    for header in &mut mk.headers {
        header.out = cut(&header.out);
        header.template = cut(&header.template);
        header.extra_inputs = header.extra_inputs.iter().map(|p| cut(p)).collect();
    }
    mk.built_sources = mk
        .built_sources
        .iter()
        .map(|(name, cond)| (cut(name), cond.clone()))
        .collect();
    mk.recipes = mk.recipes.iter().map(|(k, v)| (cut(k), v.clone())).collect();
    mk.rules = mk
        .rules
        .iter()
        .map(|(k, v)| (cut(k), v.iter().map(|p| cut(p)).collect()))
        .collect();
    mk.generator_flags = mk.generator_flags.iter().map(|(k, v)| (cut(k), v.clone())).collect();
    true
}

static ECHO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^echo '([^']*)' (>>?) ?\$@-t$").expect("a valid pattern"));
static RECIPE_SILENCERS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\$\((?:AM_V_GEN|AM_V_at|gl_V_at|AM_V_P)\)\s*)+").expect("a valid pattern"));

/// One recipe line of a candidate echo-written header: an echo adds a line, `mv $@-t $@`
/// completes the header, a `mkdir` is ignored, anything else disqualifies the rule.
fn echo_step(mk: &mut Makefile, mut rule: EchoHeader, line: &str) -> Option<EchoHeader> {
    let line = RECIPE_SILENCERS_RE.replace(line, "");
    let line = line.trim();
    if line.is_empty() || line.starts_with("$(MKDIR_P)") || line.starts_with("mkdir") {
        return Some(rule);
    }
    if let Some(echo) = ECHO_RE.captures(line) {
        if &echo[2] == ">" {
            rule.lines.clear();
        }
        rule.lines.push(echo[1].to_string());
        return Some(rule);
    }
    if MV_RE.is_match(line) {
        if !rule.lines.is_empty() {
            mk.echo_headers.push(rule);
        }
        return None;
    }
    None
}

static VARIABLE_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\$[({]([A-Za-z_][A-Za-z0-9_]*)(?::([^=]*)=([^)}]*))?[)}]$").expect("a valid pattern")
});

/// `$(VAR)` and `${VAR}` spelled out from the Makefile's own assignments, and the
/// suffix substitution `$(SRC:.c=.o)` applied (`$(CSRC:.c=.o)` in tcpdump's Makefile.in);
/// a word that is not a known variable stays as written.
pub fn expand_variables(words: &[String], variables: &IndexMap<String, Vec<String>>, depth: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in words {
        let found = VARIABLE_REF_RE
            .captures(word)
            .and_then(|m| variables.get(&m[1]).map(|value| (m, value)))
            .filter(|_| depth < 6);
        match found {
            Some((m, value)) => {
                let mut expanded = expand_variables(value, variables, depth + 1);
                if let Some(old) = m.get(2) {
                    let (old, new) = (old.as_str(), &m[3]);
                    expanded = expanded
                        .into_iter()
                        .map(|w| match w.strip_suffix(old) {
                            Some(stem) if !old.is_empty() => format!("{stem}{new}"),
                            _ => w,
                        })
                        .collect();
                }
                out.extend(expanded);
            }
            None => out.push(word.clone()),
        }
    }
    out
}

/// The options of a `$(YACC) -o $@ -p zz $<` recipe line: what the
/// rule passes besides the output, the input and the flag variables.
fn generator_flags(recipe: &str) -> Option<Vec<String>> {
    let words: Vec<&str> = recipe.split_whitespace().collect();
    let start = words.iter().position(|w| GENERATOR_RE.is_match(w))?;
    let mut flags: Vec<String> = Vec::new();
    let mut skip = false;
    for word in &words[start + 1..] {
        if skip {
            skip = false;
            continue;
        }
        if ["&&", "||", ";", "|", ">", "<", ">>"].contains(word) || word.ends_with(';') {
            break;
        }
        if ["-o", "--output"].contains(word) {
            skip = true;
            continue;
        }
        if ["$", "-o", "--output=", "--header-file=", "--defines="]
            .iter()
            .any(|p| word.starts_with(p))
        {
            continue; // $@, $<, $(AM_YFLAGS), $(YFLAGS), -o$@, the outputs the rule names
        }
        flags.push(word.to_string());
    }
    Some(flags)
}

/// `sys/stat.h` -> `sys_stat`, `getopt-cdefs.h` -> `getopt-cdefs`.
pub fn header_stem(out: &str) -> String {
    let name = out.strip_suffix(".h").unwrap_or(out);
    name.replace('/', "_")
}

/// The gnulib `GL_GENERATE_*` variable of a conditional header.
pub fn generate_variable(out: &str) -> String {
    format!("GL_GENERATE_{}", NON_ALNUM_RE.replace_all(out, "_").to_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines joined with newlines, each terminated (the shape `textwrap.dedent` gives the
    /// Python fixtures).
    fn text(lines: &[&str]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    /// Write `text` to `path`, creating its directories (`helpers.write`).
    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    fn gnulib_mk() -> String {
        text(&[
            "noinst_LIBRARIES += libgzip.a",
            "",
            "libgzip_a_SOURCES =",
            "libgzip_a_LIBADD = $(gl_libgzip_LIBOBJS)",
            "EXTRA_libgzip_a_SOURCES =",
            "",
            "## begin gnulib module alloca-opt",
            "",
            "BUILT_SOURCES += $(ALLOCA_H)",
            "",
            "if GL_GENERATE_ALLOCA_H",
            "alloca.h: alloca.in.h $(top_builddir)/config.status",
            "\t$(gl_V_at)$(SED_HEADER_STDOUT) \\",
            "\t  -e 's|@''HAVE_ALLOCA_H''@|$(HAVE_ALLOCA_H)|g' \\",
            "\t  $(srcdir)/alloca.in.h > $@-t",
            "\t$(AM_V_at)mv $@-t $@",
            "else",
            "alloca.h: $(top_builddir)/config.status",
            "\trm -f $@",
            "endif",
            "MOSTLYCLEANFILES += alloca.h alloca.h-t",
            "",
            "## end   gnulib module alloca-opt",
            "",
            "## begin gnulib module assert-h",
            "",
            "BUILT_SOURCES += $(ASSERT_H)",
            "",
            "if GL_GENERATE_ASSERT_H",
            "assert.h: assert.in.h verify.h $(top_builddir)/config.status",
            "\t$(gl_V_at){ $(SED_HEADER_STDOUT) \\",
            "\t      < $(srcdir)/assert.in.h && \\",
            "\t  sed -e 's|_gl_verify|_gl_static_assert|g' \\",
            "\t      < $(srcdir)/verify.h; \\",
            "\t} > $@-t",
            "endif",
            "",
            "## end   gnulib module assert-h",
            "",
            "## begin gnulib module c-ctype",
            "",
            "libgzip_a_SOURCES += c-ctype.h c-ctype.c",
            "",
            "## end   gnulib module c-ctype",
            "",
            "## begin gnulib module calloc-gnu",
            "",
            "EXTRA_libgzip_a_SOURCES += calloc.c",
            "",
            "## end   gnulib module calloc-gnu",
            "",
            "## begin gnulib module fcntl",
            "",
            "if GL_COND_OBJ_FCNTL",
            "libgzip_a_SOURCES += fcntl.c",
            "endif",
            "",
            "## end   gnulib module fcntl",
            "",
            "## begin gnulib module sys_stat-h",
            "",
            "BUILT_SOURCES += sys/stat.h",
            "",
            "sys/stat.h: sys_stat.in.h $(top_builddir)/config.status $(CXXDEFS_H)",
            "\t$(AM_V_GEN)$(MKDIR_P) '%reldir%/sys'",
            "\t$(gl_V_at)$(SED_HEADER_STDOUT) \\",
            "\t      -e 's|@''GUARD_PREFIX''@|GL|g' \\",
            "\t      $(srcdir)/sys_stat.in.h > $@-t",
            "\t$(AM_V_at)mv $@-t $@",
            "",
            "## end   gnulib module sys_stat-h",
        ])
    }

    fn makefile_am() -> String {
        text(&[
            "bin_PROGRAMS = gzip",
            "noinst_LIBRARIES = libver.a",
            "nodist_libver_a_SOURCES = version.c version.h",
            "",
            "gzip_SOURCES = \\",
            "  bits.c deflate.c gzip.c \\",
            "  zip.c",
            "gzip_LDADD = libver.a lib/libgzip.a",
            "gzip_LDADD += $(CLOCK_TIME_LIB) $(FDATASYNC_LIB)",
            "if IBM_Z_DFLTCC",
            "gzip_SOURCES += dfltcc.c",
            "endif",
        ])
    }

    fn s(value: &str) -> String {
        value.to_string()
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn test_gnulib_mk() {
        let mk = parse(&gnulib_mk());
        assert_eq!(mk.libraries.len(), 1);
        let library = &mk.libraries[0];
        assert_eq!(
            (library.name.as_str(), library.archive.as_str()),
            ("libgzip_a", "libgzip.a")
        );
        let sources: Vec<(&str, Option<&str>, bool, Option<&str>)> = library
            .sources
            .iter()
            .map(|s| (s.path.as_str(), s.condition.as_deref(), s.extra, s.module.as_deref()))
            .collect();
        assert_eq!(
            sources,
            vec![
                ("c-ctype.h", None, false, Some("c-ctype")),
                ("c-ctype.c", None, false, Some("c-ctype")),
                ("calloc.c", None, true, Some("calloc-gnu")),
                ("fcntl.c", Some("GL_COND_OBJ_FCNTL"), false, Some("fcntl")),
            ]
        );
        let headers: Vec<(&str, &str, Option<&str>, Vec<String>)> = mk
            .headers
            .iter()
            .map(|h| {
                (
                    h.out.as_str(),
                    h.template.as_str(),
                    h.condition.as_deref(),
                    h.extra_inputs.clone(),
                )
            })
            .collect();
        assert_eq!(
            headers,
            vec![
                ("alloca.h", "alloca.in.h", Some("GL_GENERATE_ALLOCA_H"), vec![]),
                (
                    "assert.h",
                    "assert.in.h",
                    Some("GL_GENERATE_ASSERT_H"),
                    strings(&["verify.h"])
                ),
                ("sys/stat.h", "sys_stat.in.h", None, vec![]),
            ]
        );
        let expected: IndexSet<String> =
            strings(&["GL_GENERATE_ALLOCA_H", "GL_GENERATE_ASSERT_H", "GL_COND_OBJ_FCNTL"])
                .into_iter()
                .collect();
        assert_eq!(mk.conditionals, expected);
        assert_eq!(
            mk.built_sources,
            vec![
                (s("$(ALLOCA_H)"), None),
                (s("$(ASSERT_H)"), None),
                (s("sys/stat.h"), None)
            ]
        );
        assert_eq!(header_stem("sys/stat.h"), "sys_stat");
        assert_eq!(generate_variable("getopt-cdefs.h"), "GL_GENERATE_GETOPT_CDEFS_H");
    }

    #[test]
    fn test_makefile_am() {
        let mk = parse(&makefile_am());
        let gzip = &mk.programs["gzip"];
        let sources: Vec<(&str, Option<&str>)> = gzip
            .sources
            .iter()
            .map(|s| (s.path.as_str(), s.condition.as_deref()))
            .collect();
        assert_eq!(
            sources,
            vec![
                ("bits.c", None),
                ("deflate.c", None),
                ("gzip.c", None),
                ("zip.c", None),
                ("dfltcc.c", Some("IBM_Z_DFLTCC")),
            ]
        );
        assert_eq!(
            gzip.ldadd,
            strings(&["libver.a", "lib/libgzip.a", "$(CLOCK_TIME_LIB)", "$(FDATASYNC_LIB)"])
        );
        // The Python test goes on to check `automake._link_vars` over `gzip.ldadd` with a
        // `translate.ProjectState`; those belong to the automake module's tests in the port.
        let version: Vec<&str> = mk.libraries["libver_a"]
            .sources
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(version, vec!["version.c", "version.h"]);
    }

    /// `endif COND` / `else COND` close and switch the block like the bare words (grub's
    /// generated Makefile.util.am); a program after such an `endif` is unconditional.
    #[test]
    fn test_named_else_and_endif() {
        let mk = parse(&text(&[
            "bin_PROGRAMS =",
            "if COND_GRUB_PROTECT",
            "bin_PROGRAMS += grub-protect",
            "grub_protect_SOURCES = util/grub-protect.c",
            "else !COND_GRUB_PROTECT",
            "noinst_HEADERS = x.h",
            "endif COND_GRUB_PROTECT",
            "bin_PROGRAMS += grub-mkrelpath",
            "grub_mkrelpath_SOURCES = util/grub-mkrelpath.c",
        ]));
        let conditions = |name: &str| -> Vec<Option<String>> {
            mk.programs[name].sources.iter().map(|s| s.condition.clone()).collect()
        };
        assert_eq!(conditions("grub_protect"), vec![Some(s("COND_GRUB_PROTECT"))]);
        assert_eq!(conditions("grub_mkrelpath"), vec![None]);
        let headers: Vec<(&str, Option<&str>)> = mk
            .private_headers
            .iter()
            .map(|h| (h.path.as_str(), h.condition.as_deref()))
            .collect();
        assert_eq!(headers, vec![("x.h", Some("!COND_GRUB_PROTECT"))]);
    }

    /// make's `if WINDOWSENV ... else make_SOURCES += src/posixos.c endif`: the else branch is the
    /// conditional's negation, as `if !COND` is; an `else` of a negated `if` is the conditional.
    #[test]
    fn test_else_and_negated_if_are_negations() {
        let mk = parse(&text(&[
            "bin_PROGRAMS = make",
            "make_SOURCES = src/main.c",
            "if WINDOWSENV",
            "  make_SOURCES += src/w32/w32os.c",
            "  AM_CPPFLAGS += -I $(top_srcdir)/src/w32/include",
            "else",
            "  make_SOURCES += src/posixos.c",
            "endif",
            "if !STATIC",
            "  make_SOURCES += dynamic.c",
            "else",
            "  make_SOURCES += static.c",
            "endif",
        ]));
        let sources: Vec<(&str, Option<&str>)> = mk.programs["make"]
            .sources
            .iter()
            .map(|s| (s.path.as_str(), s.condition.as_deref()))
            .collect();
        assert_eq!(
            sources,
            vec![
                ("src/main.c", None),
                ("src/w32/w32os.c", Some("WINDOWSENV")),
                ("src/posixos.c", Some("!WINDOWSENV")),
                ("dynamic.c", Some("!STATIC")),
                ("static.c", Some("STATIC")),
            ]
        );
        assert_eq!(
            mk.conditional_variables["AM_CPPFLAGS"],
            vec![
                (s("-I"), s("WINDOWSENV")),
                (s("$(top_srcdir)/src/w32/include"), s("WINDOWSENV"))
            ]
        ); // joined by the flags reader
    }

    /// Every installed or convenience target counts; yacc/lex recipes keep their options.
    #[test]
    fn test_target_kinds_and_generator_flags() {
        let mk = parse(&text(&[
            "sbin_PROGRAMS = daemon",
            "pkgextension_LTLIBRARIES = plugin.la",
            "check_PROGRAMS = unit",
            "EXTRA_PROGRAMS = maybe",
            "daemon_SOURCES = main.c grammar.y lexer.l",
            "plugin_la_SOURCES = plugin.c",
            "$(srcdir)/grammar.c: grammar.y",
            "\t$(YACC) -o $@ $(AM_YFLAGS) $(YFLAGS) $<",
            "\tsed 's/parse error/syntax error/g' < $@ > $@.tmp && mv $@.tmp $@",
            "$(srcdir)/lexer.c: lexer.l",
            "\t$(AM_V_LEX)$(LEX) -o$@ -P zz --nounistd $< && touch $@",
        ]));
        let mut programs: Vec<&String> = mk.programs.keys().collect();
        programs.sort();
        assert_eq!(programs, vec!["daemon"]);
        assert_eq!(mk.libraries["plugin_la"].archive, "plugin.la");
        let expected: IndexMap<String, Vec<String>> = [
            (s("grammar.y"), vec![]),
            (s("lexer.l"), strings(&["-P", "zz", "--nounistd"])),
        ]
        .into_iter()
        .collect();
        assert_eq!(mk.generator_flags, expected);
        assert_eq!(mk.recipes["grammar.c"][0], "$(YACC) -o $@ $(AM_YFLAGS) $(YFLAGS) $<");
    }

    /// gzip's version.c: a printf recipe, kept for the converter to translate.
    #[test]
    fn test_written_sources() {
        let mk = parse(&text(&[
            "noinst_LIBRARIES = libver.a",
            "nodist_libver_a_SOURCES = version.c version.h",
            "BUILT_SOURCES = version.c",
            "version.c: Makefile",
            "\t$(AM_V_GEN)rm -f $@",
            "\t$(AM_V_at)printf '#include <config.h>\\n' > $@t",
            "\t$(AM_V_at)printf 'char const *Version = \"$(PACKAGE_VERSION)\";\\n' >> $@t",
            "\t$(AM_V_at)mv $@t $@",
        ]));
        assert_eq!(mk.recipes["version.c"].len(), 4);
        let sources: Vec<&str> = mk.libraries["libver_a"]
            .sources
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(sources, vec!["version.c", "version.h"]);
    }

    /// `bin_PROGRAMS = @bin_PROGRAMS@` (coreutils): the candidates come from EXTRA_PROGRAMS, the
    /// placeholder is no program, and the candidates' sources and LDADD attach as usual.
    #[test]
    fn test_substituted_program_list() {
        let mk = parse(&text(&[
            "default__progs = src/ls src/cat",
            "EXTRA_PROGRAMS = $(default__progs) src/hostid",
            "bin_PROGRAMS = @bin_PROGRAMS@",
            "noinst_PROGRAMS = src/getlimits",
            "src_hostid_SOURCES = src/hostid.c src/extra.c",
            "src_ls_LDADD = $(LDADD)",
        ]));
        let expected: IndexMap<String, String> = [(s("bin_PROGRAMS"), s("bin_PROGRAMS"))].into_iter().collect();
        assert_eq!(mk.substituted_targets, expected);
        let mut names: Vec<&str> = mk.programs.values().map(|p| p.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["src/cat", "src/getlimits", "src/hostid", "src/ls"]);
        assert!(mk.programs["src_hostid"].substituted);
        assert!(!mk.programs["src_getlimits"].substituted);
        let sources: Vec<&str> = mk.programs["src_hostid"]
            .sources
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(sources, vec!["src/hostid.c", "src/extra.c"]);
        assert_eq!(mk.programs["src_ls"].ldadd, strings(&["$(LDADD)"]));
    }

    /// libgmp-mpz: `lib/gmp.h` written by echo lines under nested conditionals; the `rm -f`
    /// branch and a rule with other commands are not echo headers.
    #[test]
    fn test_echo_written_headers() {
        let mk = parse(&text(&[
            "if GL_GENERATE_GMP_H",
            "if GL_GENERATE_MINI_GMP_H",
            "lib/gmp.h: $(top_builddir)/config.status",
            "\t$(AM_V_GEN)$(MKDIR_P) '%reldir%'",
            "\t$(gl_V_at)echo '#include \"mini-gmp.h\"' > $@-t",
            "\t$(AM_V_at)echo '#if GNULIB_LIBGMP_MPQ' >> $@-t",
            "\t$(AM_V_at)mv $@-t $@",
            "endif",
            "if GL_GENERATE_GMP_GMP_H",
            "lib/gmp.h: $(top_builddir)/config.status",
            "\t$(gl_V_at)echo '#include <gmp/gmp.h>' > $@-t",
            "\t$(AM_V_at)mv $@-t $@",
            "endif",
            "else",
            "lib/gmp.h: $(top_builddir)/config.status",
            "\trm -f $@",
            "endif",
            "lib/other.h: $(top_builddir)/config.status",
            "\tsed 's/a/b/' < x > $@-t",
            "\tmv $@-t $@",
        ]));
        let headers: Vec<(&str, Vec<String>, Option<&str>)> = mk
            .echo_headers
            .iter()
            .map(|h| (h.out.as_str(), h.lines.clone(), h.condition.as_deref()))
            .collect();
        assert_eq!(
            headers,
            vec![
                (
                    "lib/gmp.h",
                    strings(&["#include \"mini-gmp.h\"", "#if GNULIB_LIBGMP_MPQ"]),
                    Some("GL_GENERATE_GMP_H && GL_GENERATE_MINI_GMP_H"),
                ),
                (
                    "lib/gmp.h",
                    strings(&["#include <gmp/gmp.h>"]),
                    Some("GL_GENERATE_GMP_H && GL_GENERATE_GMP_GMP_H")
                ),
            ]
        );
    }

    /// libssh2: `libssh2_la_SOURCES` above `lib_LTLIBRARIES = libssh2.la` still attaches.
    #[test]
    fn test_sources_before_declaration() {
        let mk = parse("libssh2_la_SOURCES = a.c b.c\nlib_LTLIBRARIES = libssh2.la\n");
        let sources: Vec<&str> = mk.libraries["libssh2_la"]
            .sources
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(sources, vec!["a.c", "b.c"]);
        assert_eq!(mk.notes, Vec::<String>::new());
    }

    /// `*_HEADERS`: installed ones are the public interface, noinst ones are not.
    #[test]
    fn test_headers_variables() {
        let mk = parse(
            "include_HEADERS = api.h\nnobase_pkginclude_HEADERS = sub/x.h\n\
             noinst_HEADERS = priv.h\nif COND\nlibfooinclude_HEADERS = cond.h\nendif\n",
        );
        let installed: Vec<(&str, Option<&str>)> = mk
            .installed_headers
            .iter()
            .map(|h| (h.path.as_str(), h.condition.as_deref()))
            .collect();
        assert_eq!(
            installed,
            vec![("api.h", None), ("sub/x.h", None), ("cond.h", Some("COND"))]
        );
        let private: Vec<&str> = mk.private_headers.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(private, vec!["priv.h"]);
    }

    /// `$(CSRC:.c=.o)`, `${VAR}` and the rules' prerequisites, as a hand-written Makefile.in has them.
    #[test]
    fn test_expand_variables_and_rules() {
        let mk = parse(
            "CSRC = a.c b.c\nOBJ = $(CSRC:.c=.o) extra.o\nPROG = tool\n\
             $(PROG): $(OBJ) libx.a\n\t$(CC) -o $@ $(OBJ)\nlibx.a: ${OBJ}\n\t$(AR) cr $@ $(OBJ)\n",
        );
        assert_eq!(
            expand_variables(&strings(&["$(OBJ)"]), &mk.variables, 0),
            strings(&["a.o", "b.o", "extra.o"])
        );
        assert_eq!(
            expand_variables(&strings(&["${OBJ}", "$(NOPE)"]), &mk.variables, 0),
            strings(&["a.o", "b.o", "extra.o", "$(NOPE)"])
        );
        assert_eq!(mk.rules["$(PROG)"], strings(&["$(OBJ)", "libx.a"]));
        assert_eq!(mk.rules["libx.a"], strings(&["${OBJ}"]));
    }

    /// automake `include` fragments are spliced in, with %reldir% / %D% / %C% resolved.
    #[test]
    fn test_read_makefile_inlines_includes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("src")).unwrap();
        write(
            &root.join("Makefile.am"),
            "bin_PROGRAMS =\ninclude src/Makemodule.am\ninclude $(top_srcdir)/extra.am\n",
        );
        write(
            &root.join("src/Makemodule.am"),
            "bin_PROGRAMS += bin/%D%tool\nbin_%C%_tool_SOURCES = %reldir%/main.c %D%/util.c\n",
        );
        write(
            &root.join("extra.am"),
            "noinst_LIBRARIES = libx.a\nlibx_a_SOURCES = %reldir%/x.c\n",
        );
        let text = read_makefile(&root.join("Makefile.am"), root, 0).unwrap();
        let mk = parse(&text);
        let mut programs: Vec<&String> = mk.programs.keys().collect();
        programs.sort();
        assert_eq!(programs, vec!["bin_srctool"]);
        // The `_SOURCES` line names another canonical form, so automake's default source applies.
        let sources: Vec<&str> = mk.programs["bin_srctool"]
            .sources
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(sources, vec!["bin/srctool.c"]);
        assert!(mk.programs["bin_srctool"].default_sources);
        assert!(text.contains("bin_src_tool_SOURCES = src/main.c src/util.c"));
        assert!(text.contains("libx_a_SOURCES = x.c")); // a fragment in the Makefile.am's own directory
        let sources: Vec<&str> = mk.libraries["libx_a"].sources.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(sources, vec!["x.c"]);
    }

    /// A fragment that includes further fragments through its own `%D%` (newlib's
    /// libc/Makefile.inc: `include %D%/argz/Makefile.inc`): the token is the fragment's directory
    /// before the include is resolved, so the chain is followed to the bottom.
    #[test]
    fn test_read_makefile_follows_includes_through_reldir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("libc/argz")).unwrap();
        write(
            &root.join("Makefile.am"),
            "noinst_LIBRARIES =\ninclude libc/Makefile.inc\n",
        );
        write(
            &root.join("libc/Makefile.inc"),
            "noinst_LIBRARIES += %D%/libc.a\ninclude %D%/argz/Makefile.inc\n",
        );
        write(
            &root.join("libc/argz/Makefile.inc"),
            "libc_libc_a_SOURCES += %D%/argz_add.c\n",
        );
        let text = read_makefile(&root.join("Makefile.am"), root, 0).unwrap();
        assert!(text.contains("include libc/argz/Makefile.inc")); // the include line, resolved and spliced
        assert!(text.contains("libc_libc_a_SOURCES += libc/argz/argz_add.c"));
        let mk = parse(&text);
        let sources: Vec<&str> = mk.libraries["libc_libc_a"]
            .sources
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(sources, vec!["libc/argz/argz_add.c"]);
    }

    /// sed's and coreutils' gnulib.mk name every file with its directory: the second input of
    /// the assert.h recipe is kept (it is not a make variable) and strip_directory cuts it with the
    /// rest.
    #[test]
    fn test_non_recursive_header_inputs() {
        let mut mk = parse(&text(&[
            "noinst_LIBRARIES += lib/libsed.a",
            "lib_libsed_a_SOURCES = lib/x.c lib/y.c",
            "if GL_GENERATE_ASSERT_H",
            "lib/assert.h: lib/assert.in.h lib/verify.h $(top_builddir)/config.status",
            "\t$(gl_V_at){ $(SED_HEADER_STDOUT) < $(srcdir)/lib/assert.in.h && \\",
            "\t  sed -e 's|_gl_verify|_gl_static_assert|g' < $(srcdir)/lib/verify.h; } > $@-t",
            "\t$(AM_V_at)mv $@-t $@",
            "endif",
        ]));
        let headers = |mk: &Makefile| -> Vec<(String, String, Vec<String>)> {
            mk.headers
                .iter()
                .map(|h| (h.out.clone(), h.template.clone(), h.extra_inputs.clone()))
                .collect()
        };
        assert_eq!(
            headers(&mk),
            vec![(s("lib/assert.h"), s("lib/assert.in.h"), strings(&["lib/verify.h"]))]
        );
        assert!(strip_directory(&mut mk, "lib"));
        assert_eq!(
            headers(&mk),
            vec![(s("assert.h"), s("assert.in.h"), strings(&["verify.h"]))]
        );
    }
}
