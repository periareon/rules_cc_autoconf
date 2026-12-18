//! Turn expanded DEFUN bodies into `autoconf` targets.
//!
//! One `Target` per expanded `AC_DEFUN` body (deduplicated by name and arguments).  Leaf macro
//! calls become `checks.*` / `macros.*` calls where the mapping is direct; `AC_REQUIRE`s and
//! calls of macros that already have a port become `deps`.  The shell between calls is parsed
//! (`shparse`) and evaluated symbolically (`dataflow`): the condition under which a call runs
//! becomes its `requires` (or a `select()` arm for `case $host_os` and configure options), and
//! assignments to substituted variables become conditional `AC_SUBST` / `M4_VARIABLE` checks.
//!
//! The output never carries a TODO.  What has no mechanical translation is looked up in the
//! decisions file (`decisions`) by a stable key; without a decision the construct is left out
//! and reported, so that regenerating from the same sources and decisions reproduces the same
//! output.
//!
//! Project mode (`project: Some(ProjectState)`) adds the configure.ac top level
//! (`translate_root`) and the gl_INIT conventions of a gnulib project.
//!
//! The Python module is one file; the Rust port keeps its types and constants here and splits
//! the `Translator` methods by concern across `body.rs`, `walk.rs`, `checks.rs`, `probes.rs`
//! and `variables.rs`, with the module-level functions in `helpers.rs`.  Two shapes differ from
//! the Python throughout: a `Node` is a `NodeRef` into `Translator::tree`, and `Ctx` owns its
//! `Target` while the body is translated (`inner` contexts are `with_inner` scopes over the
//! same `Ctx`).

pub mod body;
pub mod checks;
pub mod helpers;
pub mod probes;
pub mod variables;
pub mod walk;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;

use crate::dataflow as df;
use crate::decisions as dec;
use crate::decisions::Decisions;
use crate::index::{PortIndex, Resolution};
use crate::ir::{AttrValue, Call, CheckItem, Loc, Package, Raw, Target};
use crate::libraries;
use crate::m4args;
use crate::m4loc::{CallLocator, M4Source, Span};
use crate::markers::{Item, NodeRef, Text, Tree, normalize_path};

pub use helpers::*;

// gnulib-common helpers that have a `gl_macros` equivalent returning a list of checks.  The
// first group gets its own target per argument (shared probes); the second is inlined into
// the caller's checks.
/// gnulib helpers that get a shared-probe helper target per argument: macro -> `gl_macros` call.
pub static HELPER_TARGET_MACROS: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("gl_CHECK_FUNCS_ANDROID", "gl_macros.GL_CHECK_FUNCS_ANDROID"),
        ("gl_CHECK_FUNCS_MACOS", "gl_macros.GL_CHECK_FUNCS_MACOS"),
        ("gl_CHECK_FUNCS_ANDROID_MACOS", "gl_macros.GL_CHECK_FUNCS_ANDROID_MACOS"),
    ])
});
/// gnulib helpers inlined into the caller's checks: macro -> `gl_macros` call.
pub static HELPER_INLINE_MACROS: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("gl_NEXT_HEADERS", "gl_macros.GL_NEXT_HEADERS"),
        ("gl_CHECK_NEXT_HEADERS", "gl_macros.GL_CHECK_NEXT_HEADERS"),
    ])
});

/// Calls whose expansion we look *through*: their children are the body's statements (the
/// probe inside AC_CACHE_CHECK), their own text is boilerplate.
pub const TRANSPARENT: [&str; 2] = ["AC_CACHE_CHECK", "AC_CACHE_VAL"];
/// Substitutions `autoconf_package_info` produces from AC_INIT: never a `variable:` decision.
pub const RULES_PROVIDED_SUBSTS: [&str; 8] = [
    "PACKAGE",
    "VERSION",
    "PACKAGE_NAME",
    "PACKAGE_TARNAME",
    "PACKAGE_VERSION",
    "PACKAGE_STRING",
    "PACKAGE_BUGREPORT",
    "PACKAGE_URL",
];
/// pkg-config's macros as the converter's pkg_stub.m4 expands them: the macro's node holds a
/// RCCAC_PKG_FOUND and a RCCAC_PKG_MISSING node (args: variable, package list, action), and
/// the converter's verdict on the package list picks which one is the body's shell.
pub const PKG_MACROS: [&str; 3] = ["PKG_CHECK_MODULES", "PKG_CHECK_MODULES_STATIC", "PKG_CHECK_EXISTS"];
/// The found arm of a pkg-config macro's stub.
pub const PKG_FOUND: &str = "RCCAC_PKG_FOUND";
/// The missing arm of a pkg-config macro's stub.
pub const PKG_MISSING: &str = "RCCAC_PKG_MISSING";

/// Calls that carry no information for a port.
pub const IGNORED: [&str; 12] = [
    "AC_MSG_WARN",
    "AC_MSG_CHECKING",
    "AC_MSG_RESULT",
    "AC_MSG_NOTICE",
    "AC_CONFIG_COMMANDS",
    "AC_CONFIG_MACRO_DIRS",
    "AC_CONFIG_MACRO_DIR",
    "AC_CONFIG_AUX_DIR",
    "AC_CONFIG_SRCDIR",
    "AC_OUTPUT",
    "AC_ARG_VAR",
    "AC_PREREQ",
];

/// Compiler-warning machinery: flags belong in copts, not in checks.
pub const WARNING_MACROS: [&str; 10] = [
    "gl_WARN_ADD",
    "gl_MANYWARN_ALL_GCC",
    "gl_MANYWARN_COMPLEMENT",
    "gl_CC_GNULIB_WARNINGS",
    "gl_CC_ALLOW_WARNINGS",
    "gl_CXX_ALLOW_WARNINGS",
    "gl_COMPILER_OPTION_IF",
    "gl_UNKNOWN_WARNINGS_ARE_ERRORS",
    "gl_GCC_VERSION_IFELSE",
    "gl_WARN_ADD_IF_SUPPORTED",
];

/// The probe macros.
pub const PROBES: [&str; 4] = [
    "AC_COMPILE_IFELSE",
    "AC_LINK_IFELSE",
    "AC_PREPROC_IFELSE",
    "AC_RUN_IFELSE",
];

/// Configure options automake, libtool and gnulib add for their own machinery.
pub const TOOLING_OPTIONS: [&str; 17] = [
    "dependency-tracking",
    "silent-rules",
    "maintainer-mode",
    "libtool-lock",
    "shared",
    "static",
    "fast-install",
    "rpath",
    "nls",
    "largefile",
    "year2038",
    "cross-guesses",
    "option-checking",
    "pic",
    "gnu-ld",
    "sysroot",
    "aix-soname",
];

/// libtool's macro files: everything defined there probes the linker and the shared-library
/// conventions of the host, which Bazel's C++ toolchain owns.  Nothing of it belongs in a
/// port, so the DEFUNs are dropped wholesale.
pub const LIBTOOL_FILES: [&str; 6] = [
    "libtool.m4",
    "ltoptions.m4",
    "ltsugar.m4",
    "ltversion.m4",
    "lt~obsolete.m4",
    "ltdl.m4",
];

/// Variables of the configure environment and the compiler driver: no check ever produces
/// them, so a condition over one of them has no translation.
pub const ENVIRONMENT_VARIABLES: [&str; 41] = [
    "CC",
    "CXX",
    "CPP",
    "CXXCPP",
    "GCC",
    "GXX",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "LIBS",
    "LIBOBJS",
    "LTLIBOBJS",
    "EXEEXT",
    "OBJEXT",
    "AR",
    "ARFLAGS",
    "RANLIB",
    "LD",
    "NM",
    "STRIP",
    "INSTALL",
    "MAKE",
    "SHELL",
    "CONFIG_SHELL",
    "PATH",
    "IFS",
    "YACC",
    "LEX",
    "PKG_CONFIG",
    "DEFS",
    "ECHO_N",
    "ECHO_C",
    "ECHO_T",
    "LN_S",
    "SED",
    "GREP",
    "EGREP",
    "FGREP",
    "AWK",
    "MKDIR_P",
];

/// Autoconf's own check macros that have no port: the common ones have a fixed translation
/// (below); the rest are decisions.  Program and tool lookups (AC_PROG_*, AC_PATH_*) are never
/// checks.
pub static CHECK_BUILTIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^AC_(HEADER|FUNC|TYPE|STRUCT|C|SYS|CHECK|DECL|FIND|LIB|CXX|F77|FC)_").unwrap());

/// AC_LANG names -> the rules' language keys.
pub static LANGUAGES: LazyLock<IndexMap<&'static str, &'static str>> =
    LazyLock::new(|| IndexMap::from([("C", "c"), ("C++", "cpp")]));

pub static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-?[0-9]+$").unwrap());
pub static ALLCAPS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z][A-Z0-9_]*$").unwrap());
pub static BUILTIN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^_?(AC|AH|AM|AS|AU|m4|_m4)_").unwrap());
pub static MODULE_INDICATOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^gl_[A-Z0-9_]+_MODULE_INDICATOR$").unwrap());
/// AC_EGREP_CPP programs of the form `#if !defined X` (or `#ifndef X`) / token / `#endif`,
/// repeated: the token appears iff some macro is undefined.
pub static EGREP_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"#\s*(?:if\s*!\s*defined|ifndef)\s*\(?\s*([A-Za-z_][A-Za-z0-9_]*)\s*\)?\s*\n\s*(\S+)\s*\n\s*#\s*endif")
        .unwrap()
});

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// Label prefix for ports: "" (this repo) or "@rules_cc_autoconf".
    pub repo: String, // Python default: ""
    /// Load `autoconf_cache` as the hand ports do.
    pub in_repo: bool, // Python default: True
    /// "per-file" | "package".
    pub layout: String, // Python default: "per-file"
    /// Per-file layout: packages land at <prefix><stem>.
    pub package_prefix: String, // Python default: "m4/"
    /// Docstring URL for unported gnulib files.
    pub gnulib_commit: Option<String>, // Python default: None
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlagInfo {
    /// AC_ARG_ENABLE | AC_ARG_WITH.
    pub macro_: String,
    /// As written: "dfltcc", "gcc-warnings".
    pub option: String,
    /// The option's help text (AS_HELP_STRING's description).
    pub help: String,
    /// Whether the option is on when configure runs without it: what its not-given action does.
    /// The arms of a select() over the option are read from this (`lower.flag_arms`).
    pub default: bool, // Python default: False
    /// A `flag:` decision's default for the generated bool_flag, when it differs from configure's.
    /// Only the flag's `build_setting_default` reads it: the arms keep configure's own default, so a
    /// flipped default changes what a build does by default, not which code the option gates (gawk's
    /// `flag:mpfr: False` once made the MPFR deps and checks unconditional).
    pub build_default: Option<bool>, // Python default: None
    /// `--with-x=VALUE`: configure copies the option's value into a variable
    /// (`PPPD_RUNTIME_DIR="$with_runtime_dir"`) and tests it for emptiness alone.  A `string_flag`
    /// rather than a bool, read by the main target as a build setting (`value_option_parts`).
    pub takes_value: bool, // Python default: False
    /// The string_flag's default: what configure assigns when the option is not given, at the
    /// install directories' defaults (`${runstatedir}/pppd` is `/usr/local/var/run/pppd`), or a
    /// `flag:` decision's string.
    pub value_default: String, // Python default: ""
}

#[derive(Debug, Clone, PartialEq)]
pub struct GnulibLibrary {
    /// Its directory relative to the package (`lib`, `src/libgnu`).
    pub directory: String,
    /// The cc_library's label (`:lib/gnu`).
    pub label: String,
    /// The archive automake names it by (`libgnu.a`, `libgnu.la`): what LDADD lines list.
    pub archive: String,
    /// The `<name>_private_headers` library the sources compile with.
    pub private_headers_label: String,
}

#[derive(Debug, Clone)]
pub struct ProjectState {
    /// DEFUNs expanded inline (gnulib-comp.m4).
    pub flatten_files: IndexSet<String>,
    /// Base names of the m4 files gnulib-tool copied into the tree (gl_FILE_LIST): their macros are
    /// gnulib's, ported under their names even where the snapshot's file name is not a port's.
    pub gnulib_files: IndexSet<String>,
    /// Package -> aggregator label.
    pub gnulib_packages: IndexMap<String, String>,
    /// Header ports whose `_DEFAULTS` the script AC_REQUIREs: package -> its `:defaults` label (default_deps).
    pub gnulib_defaults: IndexMap<String, String>,
    /// GL_COND_OBJ_X -> conds.
    pub src_conditions: IndexMap<String, Vec<df::Cond>>,
    /// The rules the hand-written BUILD.bazel declares, name -> rule kind (`alias`, `string_flag`): what a
    /// `generated:` decision may name, and what an option flag of the same name steps aside for unless it is a
    /// flag itself.
    pub hand_targets: IndexMap<String, String>,
    /// A file a `generated:` decision takes from libraries (`decision.attrs(deps = [...])`) -> their
    /// labels: `deps` of every rule whose sources name the file, in its place.
    pub generated_deps: IndexMap<String, Vec<String>>,
    pub hand_packages: IndexSet<String>,
    /// The hand-written BUILD.bazel's text: what it keys a select() on (`:libz_enabled`) is an
    /// option setting the generated file must declare, reached by a translated condition or not.
    pub hand_build: String, // Python default: ""
    /// Header -> GL_GENERATE var.
    pub cond_headers: IndexMap<String, String>,
    /// GL_GENERATE var -> when it is true.
    pub header_conditions: IndexMap<String, df::Cond>,
    /// GL_COND_OBJ_X -> its lowered expression.
    pub src_condition_exprs: IndexMap<String, String>,
    /// The gnulib wrapper headers the gnulib library generates (`lib/stdio.h`), with their directory:
    /// a BUILT_SOURCES entry elsewhere names one of them, not a file to write.
    pub generated_headers: IndexSet<String>,
    /// Files of the tree that generated sources include (`colorize.c` is `#include <colorize-posix.c>`):
    /// textual headers of the library compiling them.
    pub generated_includes: IndexSet<String>,
    /// gl_GNULIB_ENABLED_<module> conditionals of gnulib-tool's --conditional-dependencies that the
    /// Makefile tests; every module is enabled, so each is provided as `true`.
    pub enabled_switches: IndexSet<String>,
    /// GL_GENERATE_<HDR>_H switches of the conditional wrapper headers; the ones no port provides are set
    /// to false (the system header is used).
    pub generate_defaults: IndexSet<String>,
    /// GNULIB_<MODULE> defines of the library's gl_INIT (gl_MODULE_INDICATOR), 1 in config.h.
    pub indicator_defines: Vec<String>,
    /// GNULIB_X -> IN_PKG_GNULIB_TESTS (or the number the define carries, as `literal` reads it).
    pub indicator_test_defines: IndexMap<String, dec::Scalar>,
    /// @GNULIB_X@ substitutions the library's gl_INIT turns on (1): the wrapper headers' module indicators.
    pub indicator_substs: Vec<String>,
    /// gl_<HEADER>_MODULE_INDICATOR in the tests' gl_INIT: GNULIB_X -> IN_<PKG>_GNULIB_TESTS, the
    /// @GNULIB_X@ the library's wrapper headers read (0 there, 1 in the tests).
    pub indicator_test_substs: IndexMap<String, String>,
    /// bool_flag name -> info.
    pub flags: IndexMap<String, FlagInfo>,
    /// AC_INIT's arguments (quadrigraphs undone); None until AC_INIT is seen.
    pub init_args: Option<Vec<String>>, // Python default: None
    /// Whether the script calls AM_INIT_AUTOMAKE.
    pub automake: bool, // Python default: False
    /// AC_CONFIG_HEADERS entries (`config.h`, `lib/config.h:lib/config.hin`).
    pub config_headers: Vec<String>,
    /// AC_CONFIG_SUBDIRS: sub-configures, literal names.
    pub config_subdirs: Vec<String>,
    /// Sub-configure -> the condition its AC_CONFIG_SUBDIRS call ran under (`project._subdir_gates`).
    pub subdir_conditions: IndexMap<String, df::Cond>,
    /// AC_CONFIG_FILES entries (`Makefile`, `src/Makefile`).
    pub config_files: Vec<String>,
    /// AM_CONDITIONAL name -> the condition under which it holds.
    pub am_conditionals: IndexMap<String, df::Cond>,
    /// AM_CONDITIONAL name -> its shell test as written, for AM_COND_IF's synthesized `if`.
    pub am_conditional_tests: IndexMap<String, String>,
    /// The gnulib libraries of the tree, in the order their fragments were found.
    pub gnulib_libraries: Vec<GnulibLibrary>,
    /// Library label -> its _private_headers label.
    pub private_header_libs: IndexMap<String, String>,
    /// autoconf_hdr target names, first is "config".
    pub config_targets: Vec<String>,
    /// AC_CONFIG_FILES outputs that are headers (in config_headers).
    pub subst_headers: Vec<String>,
    /// PACKAGE_TARNAME: automake's $(PACKAGE) in installation directories.
    pub tarname: String, // Python default: ""
    /// config_headers (+ top_headers) labels.
    pub header_libraries: Vec<String>,
    /// Unconditional AC_SUBST literals.
    pub literal_substs: IndexMap<String, String>,
    /// Every literal the main target's AC_SUBSTs give a variable: unconditionally, under a
    /// condition, or in a select() arm (`LIBLZMA` = `-llzma` where the library was found).
    pub subst_values: IndexMap<String, Vec<String>>,
    /// The substitutions one select() of the main target gives a literal in every arm
    /// (`ISC_THREAD_DIR` = `pthreads` under `:threads_enabled`, `nothreads` otherwise):
    /// variable -> arm label -> value.
    pub subst_arms: IndexMap<String, IndexMap<String, String>>,
    /// AC_SUBST_FILE variable -> the file of the tree whose text replaces `@NAME@`, from the
    /// project root (BIND's `LIBISC_API` = `lib/isc/api`, `BIND9_MAKE_RULES` = `make/rules.in`).
    pub subst_files: IndexMap<String, String>,
    /// Names that are a port subst and a define (index).
    pub port_ambiguous: IndexSet<String>,
    /// Substitutions the ports provide (index).
    pub port_substs: IndexSet<String>,
    /// Substitutions some port's checks produce, a probe's `subst =` included (index): a result of the
    /// name exists on every platform, so a condition names it bare (a platform arm may substitute a
    /// constant where the probe does not run, as spawn_h's HAVE_POSIX_SPAWN on Windows).
    pub port_result_substs: IndexSet<String>,
    /// Substitutions a port's own `checks.AC_SUBST` produces (index): a condition over such a name
    /// is that result, where a HAVE_* a probe alone produces is the probe's success.
    pub port_plain_substs: IndexSet<String>,
    /// HAVE_* name -> the cache variable of the port probe producing it (index), for spelling
    /// gnulib.mk's `test $HAVE_X = 0` as `!ac_cv_func_x`: the rules resolve the bare name to the
    /// header's default (1) where the probe failed and defined nothing.
    pub port_probes: IndexMap<String, String>,
    /// M4 variables the ports provide (index): gnulib's HAVE_<MODULE> shell variables that a port tracks
    /// without substituting (obstack's HAVE_OBSTACK), which gnulib's replacement rule reads too.
    pub port_variables: IndexSet<String>,
    /// Automake conditionals the ports spell.
    pub port_conditionals: IndexMap<String, String>,
    /// A standard the script forces with CFLAGS=-std=...: pinned on every target (`pinned_standards`)
    /// and recorded by a checks.AC_LANG_STANDARD of the main target.
    pub c_standard: Option<String>, // Python default: None
    /// The same for CXXFLAGS=-std=....
    pub cxx_standard: Option<String>, // Python default: None
    /// Standards a check already records (AC_PROG_CC_C99, AX_CXX_COMPILE_STDCXX, or one added for the
    /// above), by their ISO name (`gnu11` -> `c11`): a second one would be a duplicate producer.
    pub required_standards: IndexSet<String>,
    /// `-std=` found in a Makefile's flags, per language.
    pub makefile_standards: IndexMap<String, String>,
    /// Language (`C` / `CXX`) -> the standard, as spelled on the command line (`gnu99`), that configure
    /// switches the compiler into for the whole build (AC_PROG_CC_C99, AX_CXX_COMPILE_STDCXX, `-std=` in
    /// the flags): `project._standard_flags` pins it on every target and check of the package (see
    /// `common.standard_statement`), and `standard_origins` says what set it, for the comment.
    pub pinned_standards: IndexMap<String, String>,
    /// Language -> what in the script chose `pinned_standards[lang]` (`AC_PROG_CC_C99`).
    pub standard_origins: IndexMap<String, String>,
    /// The .in.h templates of the gnulib library.
    pub templates: Vec<PathBuf>,
    /// The options the package renders flags for (`project._option_rules`), what a sub-configure
    /// may share.
    pub option_names: Vec<String>,
    /// Substituted variable -> the value option it takes (`PPPD_RUNTIME_DIR` -> `runtime_dir`):
    /// the main target reads the flag as a `build_settings` entry, which substitutes `@VAR@` and
    /// is the make variable a `-D` of it in a Makefile's CPPFLAGS reads (`$(PPPD_RUNTIME_DIR)`).
    pub template_vars: IndexMap<String, String>,
    /// The root package's options this sub-configure's script declares too (gawk's extension/
    /// runs the same MPFR macro): its selects key on the root's `//:<name>_enabled`, and it declares
    /// no flag of its own, so one `--//:<name>` switches the whole module.
    pub shared_options: IndexSet<String>,
    /// Label -> (option, value).
    pub option_settings: IndexMap<String, (String, String)>,
    /// Option -> the literals other than yes/no the script compares it with (`--with-ssl=openssl`).
    pub flag_values: IndexMap<String, IndexSet<String>>,
    /// Literal the not-given branch assigns.
    pub flag_defaults: IndexMap<String, String>,
    /// Registry modules (tools/convert/libraries.py) MODULE.bazel declares: module -> version.
    pub external_modules: IndexMap<String, String>,
    /// Registry libraries configure puts in LIBS (AC_CHECK_LIB, AC_SEARCH_LIBS, `-l` by hand), which
    /// every target links: `-l` name -> label.
    pub configure_libs: IndexMap<String, String>,
    /// Label of a `configure_libs` library -> the one configure-option `select()` arm every check
    /// that probes it sits in (gawk's `-lmpfr -lgmp` under --enable-mpfr): what links it depends on
    /// it in that arm, as configure only finds it there (`results._library_check_targets`).  A
    /// library probed unconditionally, or by no check at all, is not listed and is every target's.
    pub library_arms: IndexMap<String, String>,
    /// The option combinations configure refuses with an AC_MSG_ERROR of its own
    /// (ppp's `--without-openssl` with EAP-TLS or PEAP still on): config_setting name -> the
    /// value of each option's flag there.  The main target fails the build in those settings.
    pub error_settings: IndexMap<String, IndexMap<String, bool>>,
    /// The message of each such error, by the name of its `select()` family
    /// (`configure_error_1`).
    pub error_messages: IndexMap<String, String>,
    /// Label of a registry library -> the path condition of every shell assignment that spells
    /// its `-l` flag (BIND's `or_readline="-lreadline"` inside `case "$use_readline"`): where a
    /// library no check probes is linked by hand, which decides its arm as the probes would.
    pub library_assignments: IndexMap<String, Vec<df::Cond>>,
    /// `-l` name of a registry library -> what the script checks while its own shell has the
    /// library in `LIBS` (the functions of an AC_CHECK_FUNCS, the module's headers a probe
    /// includes): those checks link against it, whatever their names say.
    pub library_symbols: IndexMap<String, IndexSet<String>>,
    /// Substitutions holding the `-l` flag of a system library configure appends to LIBS (an
    /// AC_SEARCH_LIBS result, AC_CHECK_LIB's default action), which every target links through the
    /// shared `autoconf_linkopts`, as LIBS is: `-ldl` for dlopen on glibc before 2.34.
    pub configure_link_vars: Vec<String>,
    /// `FUSE_LIBS` -> the registry library labels a found PKG_CHECK_MODULES stands for: the deps of what links `$(FUSE_LIBS)`.
    pub pkg_libs: IndexMap<String, Vec<String>>,
    /// `X_LIBS` -> the condition its PKG_CHECK_MODULES ran under (grep's pcre under --enable-perl-regexp):
    /// what links `$(X_LIBS)` depends on the library under the same select() arm.
    pub pkg_conditions: IndexMap<String, df::Cond>,
    /// Registry libraries found through pkg-config: `cc_deps` of the root targets, so later probes see them.
    pub pkg_cc_deps: IndexSet<String>,
    /// The `pkg_cc_deps` labels the script appends to `LIBS` itself (`LIBS="$LIBS $X_LIBS"`):
    /// linked by every target, as `configure_libs`.
    pub pkg_in_libs: IndexSet<String>,
    /// The literal `-D` / `-U` words the script appends to `CPPFLAGS` for good (BIND's
    /// `-D_GNU_SOURCE` on Linux), each with the conditions it is appended under: `copts` of
    /// every check, as configure's later probes compile with them.
    pub probe_defines: IndexMap<String, Vec<df::Cond>>,
    /// configure's value of a substituted `*_PROGRAMS` variable (coreutils' `bin_PROGRAMS = @bin_PROGRAMS@`):
    /// variable -> the programs it names, each with the condition configure lists it under.
    pub program_lists: IndexMap<String, Vec<ListedProgram>>,
    /// Words a probe's action appends to a shell list variable (`gl_ADD_PROG([optional_bin_progs], [hostid])`
    /// in AC_CHECK_FUNCS' action-if-found): variable -> (word, condition, where).
    pub shell_list_appends: IndexMap<String, Vec<(String, df::Cond, String)>>,
    /// Templates the converter writes next to the BUILD file (path -> text): the wrapper headers a
    /// gnulib.mk recipe writes with echo lines, rendered as one autoconf_hdr template.
    pub extra_templates: IndexMap<String, String>,
    /// The package in the module (`.` at the root; gawk's `extension`): the scope of `library:` decisions.
    pub package_path: String, // Python default: "."
    /// Every result name the project's checks or the ports they depend on produce: a source condition
    /// naming anything else (a check an IGNORE decision dropped) cannot be evaluated.
    pub produced_results: IndexSet<String>,
    /// AC_CONFIG_LIBOBJ_DIR: where AC_LIBOBJ's replacement sources live (libpcap's missing/).
    pub libobj_dir: String, // Python default: ""
    /// GL_COND_OBJ_STRLCPY -> strlcpy (AC_LIBOBJ's argument).
    pub libobj_names: IndexMap<String, String>,
    /// Substituted variables whose value is a list of source files configure computes (libpcap's
    /// `PLATFORM_C_SRC="pcap-linux.c"`, `MODULE_C_SRC="$MODULE_C_SRC pcap-usb-linux.c"`): variable -> the
    /// files, each under the condition configure lists it.
    pub subst_sources: IndexMap<String, Vec<(String, df::Cond)>>,
    /// Headers a `generated:` decision or recipe writes, by directory: automake's -I. lets every
    /// target of the directory include them (coreutils' src/version.h), so they join their srcs.
    pub generated_dir_headers: IndexMap<String, Vec<String>>,
    /// Programs emitted with `tags = ["manual"]`: configure builds them only when a probe holds, which a
    /// target's existence cannot depend on: (target name, the condition as text).
    pub manual_programs: Vec<(String, String)>,
}

/// The Python dataclass defaults: every collection empty, `package_path` the root package.
impl Default for ProjectState {
    fn default() -> Self {
        Self {
            flatten_files: Default::default(),
            gnulib_files: Default::default(),
            gnulib_packages: Default::default(),
            gnulib_defaults: Default::default(),
            src_conditions: Default::default(),
            hand_targets: Default::default(),
            hand_packages: Default::default(),
            hand_build: Default::default(),
            cond_headers: Default::default(),
            header_conditions: Default::default(),
            src_condition_exprs: Default::default(),
            generated_headers: Default::default(),
            generated_includes: Default::default(),
            enabled_switches: Default::default(),
            generate_defaults: Default::default(),
            indicator_defines: Default::default(),
            indicator_test_defines: Default::default(),
            indicator_substs: Default::default(),
            indicator_test_substs: Default::default(),
            flags: Default::default(),
            init_args: Default::default(),
            automake: Default::default(),
            config_headers: Default::default(),
            config_subdirs: Default::default(),
            subdir_conditions: Default::default(),
            config_files: Default::default(),
            am_conditionals: Default::default(),
            am_conditional_tests: Default::default(),
            gnulib_libraries: Default::default(),
            private_header_libs: Default::default(),
            config_targets: Default::default(),
            subst_headers: Default::default(),
            tarname: Default::default(),
            header_libraries: Default::default(),
            literal_substs: Default::default(),
            subst_values: Default::default(),
            subst_arms: Default::default(),
            subst_files: Default::default(),
            port_ambiguous: Default::default(),
            port_substs: Default::default(),
            port_result_substs: Default::default(),
            port_plain_substs: Default::default(),
            port_probes: Default::default(),
            port_variables: Default::default(),
            port_conditionals: Default::default(),
            c_standard: Default::default(),
            cxx_standard: Default::default(),
            required_standards: Default::default(),
            makefile_standards: Default::default(),
            pinned_standards: Default::default(),
            standard_origins: Default::default(),
            templates: Default::default(),
            option_names: Default::default(),
            template_vars: Default::default(),
            shared_options: Default::default(),
            option_settings: Default::default(),
            flag_values: Default::default(),
            flag_defaults: Default::default(),
            external_modules: Default::default(),
            configure_libs: Default::default(),
            library_arms: Default::default(),
            library_assignments: Default::default(),
            error_settings: Default::default(),
            error_messages: Default::default(),
            configure_link_vars: Default::default(),
            pkg_libs: Default::default(),
            pkg_conditions: Default::default(),
            pkg_cc_deps: Default::default(),
            pkg_in_libs: Default::default(),
            library_symbols: Default::default(),
            generated_deps: Default::default(),
            probe_defines: Default::default(),
            program_lists: Default::default(),
            shell_list_appends: Default::default(),
            extra_templates: Default::default(),
            package_path: ".".to_string(),
            produced_results: Default::default(),
            libobj_dir: Default::default(),
            libobj_names: Default::default(),
            subst_sources: Default::default(),
            generated_dir_headers: Default::default(),
            manual_programs: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub notes: Vec<String>,
    pub unresolved: IndexSet<String>,
    pub inlined: IndexSet<String>,
}

#[derive(Debug)]
pub struct Ctx {
    /// The target the body's checks and deps go to.
    pub target: Target,
    /// The path key of the target's package in `Translator::packages` (where helper targets are added).
    pub package: String,
    /// The AC_LANG stack (`c` / `cpp`); the last entry is the current language.
    pub lang: Vec<String>,
    /// The dataflow of the body's shell.
    pub analysis: df::Analysis,
    /// The m4 file the body comes from.
    pub file: Option<String>, // Python default: None
    /// Finds the body's macro calls in its m4 source (None for the configure.ac top level).
    pub locator: Option<CallLocator>, // Python default: None
    /// The cache variable of the enclosing AC_CACHE_CHECK, which names its probe.
    pub cache: Option<String>, // Python default: None
    /// AC_CACHE_CHECK text, attached to its probe.
    pub cache_comment: Option<String>, // Python default: None
    /// Inherited by the children of a transparent call.
    pub guard: df::Cond, // Python default: df.TRUE
    /// var -> source comment.
    pub explicit_substs: IndexMap<String, String>,
    /// Cache vars bound to probes.
    pub probe_vars: IndexSet<String>,
    /// Names AC_DEFINE'd in this body.
    pub defines: IndexSet<String>,
    /// Cache vars whose probe was left out (undecided / IGNORE).
    pub dropped: IndexSet<String>,
    /// Emit ALLCAPS shell variables as substs.
    pub auto_variables: bool, // Python default: True
    /// The configure.ac top level.
    pub root: bool, // Python default: False
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ListedProgram {
    /// As configure spells it (`hostid`, `src/libstdbuf.so`); automake's `src/` prefix and `$(EXEEXT)` removed.
    pub name: String,
    /// The condition configure lists it under (TRUE for the unconditional ones).
    pub cond: df::Cond,
    /// Where the listing comes from, for the report (`AC_CHECK_FUNCS([gethostid]) action-if-found`).
    pub source: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            repo: String::new(),
            in_repo: true,
            layout: "per-file".to_string(),
            package_prefix: "m4/".to_string(),
            gnulib_commit: None,
        }
    }
}

impl FlagInfo {
    /// The bool_flag's `build_setting_default`: the decision's, else configure's.
    pub fn generated_default(&self) -> bool {
        self.build_default.unwrap_or(self.default)
    }
}

impl ProjectState {
    /// The registry module name the project converts to (AC_INIT's tarname, lower-cased).
    pub fn module_name(&self) -> String {
        static NOT_MODULE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9_.-]").unwrap());
        NOT_MODULE.replace_all(&self.tarname.to_lowercase(), "_").into_owned()
    }

    /// The config_setting label of option `name` at `value`, recorded in `option_settings`.
    pub fn label(&mut self, name: &str, value: &str) -> String {
        let package = if self.shared_options.contains(name) { "//" } else { "" };
        let label = if value == "yes" {
            format!("{package}:{name}_enabled")
        } else {
            format!("{package}:{name}_{}", slug(value))
        };
        self.option_settings
            .insert(label.clone(), (name.to_string(), value.to_string()));
        label
    }

    /// The literals other than yes/no the script compares option `name` with.
    pub fn values(&self, name: &str) -> IndexSet<String> {
        self.flag_values.get(name).cloned().unwrap_or_default()
    }

    /// Whether the option's bool_flag is on by default (`FlagInfo.default`).
    pub fn default(&self, name: &str) -> bool {
        self.flags.get(name).map(|info| info.default).unwrap_or(false)
    }
}

impl crate::lower::OptionTable for ProjectState {
    fn label(&mut self, name: &str, value: &str) -> String {
        ProjectState::label(self, name, value)
    }

    fn values(&self, name: &str) -> std::collections::BTreeSet<String> {
        self.flag_values
            .get(name)
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn default(&self, name: &str) -> bool {
        ProjectState::default(self, name)
    }
}

impl Report {
    /// Add `text` once.
    pub fn note(&mut self, text: &str) {
        if !self.notes.iter().any(|n| n == text) {
            self.notes.push(text.to_string());
        }
    }
}

impl Ctx {
    /// A context for the body of `target` in package `package`, as the Python constructs one.
    pub fn new(target: Target, package: &str, lang: Vec<String>, analysis: df::Analysis) -> Self {
        Self {
            target,
            package: package.to_string(),
            lang,
            analysis,
            file: None,
            locator: None,
            cache: None,
            cache_comment: None,
            guard: df::Cond::TRUE,
            explicit_substs: IndexMap::new(),
            probe_vars: IndexSet::new(),
            defines: IndexSet::new(),
            dropped: IndexSet::new(),
            auto_variables: true,
            root: false,
        }
    }

    /// The current language: the top of the AC_LANG stack, `c` when empty.
    pub fn language(&self) -> &str {
        self.lang.last().map(String::as_str).unwrap_or("c")
    }

    /// `<target> (<file>)` for messages.
    pub fn where_(&self) -> String {
        format!("{} ({})", self.target.name, self.file.as_deref().unwrap_or("?"))
    }
}

/// Translate the selected DEFUN bodies of a tree.
#[derive(Debug)]
pub struct Translator {
    /// The expansion's marker tree; every `NodeRef` indexes it.
    pub tree: Tree,
    /// The hand ports' index, when ports resolve through it.
    pub index: Option<PortIndex>,
    /// The m4 files whose DEFUNs are translated (normalized paths).
    pub selected: IndexSet<String>,
    /// The base names of `selected`.
    pub selected_names: IndexSet<String>,
    /// The m4 sources by normalized path, shared with the call locators.
    pub sources: IndexMap<String, Rc<M4Source>>,
    /// The name of the target whose body `analyze` is reading: an anonymous probe is named after
    /// it (`anonymous_name_in`).
    pub analysis_target: String,
    /// The condition the body under analysis runs under in its caller (an inlined macro's call
    /// guard; TRUE for a body of its own), for what the analysis records about the whole script.
    pub analysis_guard: df::Cond,
    /// The headers `host_searches` took as found, each noted once.
    pub host_headers_found: IndexSet<String>,
    /// The layout options.
    pub options: Options,
    /// Project mode's state, None for single m4 files.
    pub project: Option<ProjectState>,
    /// The decisions file (an empty table when none was given).
    pub decisions: Decisions,
    /// (macro, expansion line) -> the name given to an anonymous probe.
    pub anonymous_names: IndexMap<(String, i64), String>,
    /// PKG_CHECK_MODULES list -> verdict.
    pub pkg_verdicts: IndexMap<String, (bool, Vec<libraries::Library>, String)>,
    /// (macro, expansion line) -> the m4 location of an anonymous probe, when found.
    pub anonymous_locs: IndexMap<(String, i64), Option<(String, i64)>>,
    /// The conversion report.
    pub report: Report,
    /// Definition file of every expanded DEFUN (for resolving AC_REQUIREs).
    pub defun_files: IndexMap<String, String>,
    /// The packages built, by path (`Package::path`).
    pub packages: IndexMap<String, Package>,
    /// (DEFUN name, its arguments) -> (package path, target name) of the target already made
    /// for it; the Python keeps the `Target` itself.
    pub translated: IndexMap<(String, Vec<String>), (String, String)>,
    /// Macro nothing defined -> first body it was seen in.
    pub undefined_macros: IndexMap<String, String>,
    /// PACKAGE_TARNAME of the configure.ac, as AC_INIT defaults it.
    pub tarname: Option<String>,
    /// Cache variables no check carries (multi-valued chains).
    pub dropped_global: IndexSet<String>,
    /// Cache / action variables of compiler-option tests.
    pub toolchain_vars: IndexSet<String>,
    /// Variable -> the DEFUN bodies (node ids) whose own shell assigns it; computed on first use.
    pub assigners: Option<IndexMap<String, IndexSet<u64>>>,
    /// Every cache variable and ALLCAPS shell variable something in the whole configure script
    /// sets.  One outside this set is never set: configure reads it as empty, and so does the
    /// translation.
    pub cache_vars_set: IndexSet<String>,
    /// The first decisions-file error a handler met.  The Python raises it out of the handler;
    /// the handlers here return plain values, so `request_or_defer` records it and `translate`
    /// / `translate_root` return it instead of their result.
    pub decision_error: Option<dec::DecisionError>,
}

impl Translator {
    /// A translator over `tree`, as the Python `Translator.__init__`.
    pub fn new(
        tree: Tree,
        index: Option<PortIndex>,
        selected_files: &IndexSet<String>,
        m4_sources: &IndexMap<String, String>,
        options: Options,
        project: Option<ProjectState>,
        decisions: Option<Decisions>,
    ) -> Self {
        let selected: IndexSet<String> = selected_files.iter().map(|f| normalize_path(f)).collect();
        let selected_names: IndexSet<String> = selected.iter().map(|f| basename(f)).collect();
        let sources: IndexMap<String, Rc<M4Source>> = m4_sources
            .iter()
            .map(|(k, v)| (normalize_path(k), Rc::new(M4Source::new(v))))
            .collect();
        let mut defun_files: IndexMap<String, String> = IndexMap::new();
        for node in tree.defuns(true) {
            let data = &tree[node];
            if let Some(file) = data.loc_file()
                && !defun_files.contains_key(&data.name)
            {
                defun_files.insert(data.name.clone(), file);
            }
        }
        let tarname = Self::tarname(&tree);
        let mut cache_vars_set = Self::collect_cache_vars(&tree);
        for text in m4_sources.values() {
            // ports' m4 files, which the expansion may not spell out
            cache_vars_set.extend(assigned_names(text));
        }
        let mut translator = Self {
            tree,
            index,
            selected,
            selected_names,
            sources,
            analysis_target: String::new(),
            analysis_guard: df::Cond::TRUE,
            host_headers_found: IndexSet::new(),
            options,
            project,
            decisions: decisions.unwrap_or_default(),
            anonymous_names: IndexMap::new(),
            pkg_verdicts: IndexMap::new(),
            anonymous_locs: IndexMap::new(),
            report: Report::default(),
            defun_files,
            packages: IndexMap::new(),
            translated: IndexMap::new(),
            undefined_macros: IndexMap::new(),
            tarname,
            dropped_global: IndexSet::new(),
            toolchain_vars: IndexSet::new(),
            assigners: None,
            cache_vars_set,
            decision_error: None,
        };
        if translator.project.is_some() {
            let option_values = Self::collect_option_values(&translator.tree);
            let standard_flags = Self::collect_standard_flags(&translator.tree);
            let project = translator.project.as_mut().expect("checked above");
            for (option, values) in option_values {
                project.flag_values.entry(option).or_default().extend(values);
            }
            for (lang, flag) in standard_flags {
                translator.set_standard(&lang, &flag["-std=".len()..]);
            }
        }
        translator
    }

    /// The project state of project mode.  The project-mode handlers run only when `project`
    /// was given (their callers check); reaching one without it is a bug.
    pub fn state(&mut self) -> &mut ProjectState {
        self.project
            .as_mut()
            .expect("project mode only: no ProjectState was given")
    }

    /// The project state, read only.
    pub fn state_ref(&self) -> &ProjectState {
        self.project
            .as_ref()
            .expect("project mode only: no ProjectState was given")
    }

    /// `describe` over the project's own option switches; plain `describe` outside project mode.
    pub fn describe_cond(&self, cond: &df::Cond) -> String {
        match self.project.as_ref() {
            Some(state) => describe_in(state, cond),
            None => describe(cond),
        }
    }

    /// The port index, which the callers of the port-resolving handlers check for.
    pub fn ports(&self) -> &PortIndex {
        self.index
            .as_ref()
            .expect("the ports index is needed here: the callers check for it")
    }

    /// `request` for the handlers that return plain values: a decisions-file error is recorded
    /// in `decision_error` (the first one wins) and reads as no decision, so the handler drops
    /// the construct as it would for an undecided one; `translate` raises the error afterwards,
    /// as the Python's exception would have before any file was written.
    #[allow(clippy::too_many_arguments)]
    pub fn request_or_defer(
        &mut self,
        key: &str,
        kind: &str,
        ctx: &mut Ctx,
        summary: &str,
        context: Option<&IndexMap<String, dec::ContextValue>>,
        node: Option<NodeRef>,
        macro_: Option<(String, Option<String>)>,
        shell: Option<&Vec<String>>,
    ) -> Option<dec::Decision> {
        match self.request(key, kind, ctx, summary, context, node, macro_, shell) {
            Ok(decision) => decision,
            Err(error) => {
                self.decision_error.get_or_insert(error);
                None
            }
        }
    }

    /// The Python `_Ctx.inner`: run `f` over `ctx` with the cache variable, its comment and the
    /// guard of a transparent call's children, the rest of the body state shared, and restore
    /// them after.
    pub fn with_inner<R>(
        &mut self,
        ctx: &mut Ctx,
        cache: Option<String>,
        cache_comment: Option<String>,
        guard: df::Cond,
        f: impl FnOnce(&mut Self, &mut Ctx) -> R,
    ) -> R {
        let saved = (
            std::mem::replace(&mut ctx.cache, cache),
            std::mem::replace(&mut ctx.cache_comment, cache_comment),
            std::mem::replace(&mut ctx.guard, guard),
        );
        let result = f(self, ctx);
        ctx.cache = saved.0;
        ctx.cache_comment = saved.1;
        ctx.guard = saved.2;
        result
    }
}
