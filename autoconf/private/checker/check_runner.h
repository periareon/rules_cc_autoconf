#pragma once

#include <filesystem>
#include <map>
#include <optional>
#include <string>
#include <vector>

#include "autoconf/private/checker/check.h"
#include "autoconf/private/checker/check_result.h"
#include "autoconf/private/checker/config.h"

namespace rules_cc_autoconf {

/**
 * @brief Executes autoconf-style configuration checks.
 *
 * Runs various types of checks (headers, functions, types, etc.) by compiling
 * and optionally running test programs using the configured toolchain.
 */
class CheckRunner {
   public:
    /**
     * @brief Construct a CheckRunner with the given configuration.
     * @param config Configuration containing compiler info and checks to run.
     *               Must remain valid for the lifetime of CheckRunner.
     */
    explicit CheckRunner(const Config& config);

    /**
     * @brief Run a single check.
     *
     * Dispatches on the check type; a `code` list is tried in order
     * (see Check::alternative_codes()).
     *
     * @param check Check object describing the check to perform.
     * @return CheckResult containing the result of the check.
     */
    CheckResult run_check(const Check& check);

    /**
     * @brief Set defines from required checks (dependencies).
     * @param required_defines Map of define names to their values from required
     * checks.
     */
    void set_required_defines(
        const std::map<std::string, std::string>& required_defines);

    /**
     * @brief Set dependent check results for compile_defines lookup.
     * @param dep_results Map of define names to their check results from
     * dependent checks.
     */
    void set_dep_results(const std::map<std::string, CheckResult>& dep_results);

    /**
     * @brief Set the source file identifier and directory from the check JSON
     * path.
     *
     * The source_id is used as the base name for generated conftest source
     * files. The source_dir controls where those files are written (next to
     * the check JSON file). Typically derived from the check JSON path by
     * replacing ".json" with ".conftest", producing filenames like
     * "ac_cv_header_stdio_h.check.conftest.c" in the same directory.
     *
     * @param source_id The identifier to use for source file naming.
     * @param source_dir The directory where source files should be written
     *                   (parent of the check JSON file).
     */
    void set_source_id(const std::string& source_id,
                       const std::filesystem::path& source_dir);

    // Deleted copy and move assignment operators (const reference member)
    CheckRunner& operator=(const CheckRunner&) = delete;
    CheckRunner& operator=(CheckRunner&&) = delete;

   private:
    const Config& config_;                ///< Reference to the configuration
    std::vector<CheckResult> results_{};  ///< Accumulated check results
    ///< Map of define names from required checks (dependencies) to their values
    std::map<std::string, std::string> required_defines_{};
    ///< Map of define names to check results from dependent checks (for
    ///< compile_defines lookup)
    std::map<std::string, CheckResult> dep_results_{};
    ///< Source file identifier derived from check JSON filename, used as the
    ///< base name for conftest source files to ensure global uniqueness
    std::string source_id_;
    ///< Directory where conftest source files are written (next to the check
    ///< JSON file), provided by Bazel via the check path
    std::filesystem::path source_dir_;

    /**
     * @brief Run one probe of a check with its first program only.
     * @param check Check object describing the check to perform.
     * @return CheckResult of this single probe.
     */
    CheckResult dispatch_check(const Check& check);

    /** @brief Check if a function exists and can be linked. */
    CheckResult check_function(const Check& check);

    /** @brief Check if a library provides a function. */
    CheckResult check_lib(const Check& check);

    /** @brief Check if a type exists. */
    CheckResult check_type_check(const Check& check);

    /** @brief Check if code compiles successfully. */
    CheckResult check_compile(const Check& check);

    /** @brief Check if code compiles and links. */
    CheckResult check_link(const Check& check);

    /** @brief Produce the define value for the check unconditionally. */
    CheckResult check_define(const Check& check);

    /** @brief Determine the size of a type. */
    CheckResult check_sizeof(const Check& check);

    /** @brief Determine the alignment of a type. */
    CheckResult check_alignof(const Check& check);

    /** @brief Compute an integer value at compile time. */
    CheckResult check_compute_int(const Check& check);

    /** @brief Check if a declaration exists. */
    CheckResult check_decl(const Check& check);

    /** @brief Check if a struct/union member exists. */
    CheckResult check_member(const Check& check);

    /** @brief Always-fail check that produces #undef in config.h. */
    CheckResult check_fail(const Check& check);

    /** @brief Resolve system header for #include_next replacement. */
    CheckResult check_gl_next_header(const Check& check);

    /** @brief Search for function in libc then in a list of libraries. */
    CheckResult check_search_libs(const Check& check);

    /**
     * @brief Try to compile code with the configured compiler.
     * @param code Source code to compile.
     * @param language Language of the code ("c" or "cpp").
     * @param extra_copts Additional compiler flags appended after toolchain
     * flags.
     * @return true if compilation succeeded, false otherwise.
     */
    bool try_compile(const std::string& code, const std::string& language = "c",
                     const std::vector<std::string>& extra_copts = {});

    /**
     * @brief Try to link an object file into an executable.
     * @param object_file Path to the object file to link.
     * @param executable Path where the executable should be created.
     * @param language Language of the code ("c" or "cpp").
     * @param extra_linkopts Per-check linker flags, in place of the linkopts
     * marker.
     * @param libraries Library names (without -l) linked right after the
     * object, before the cc_deps archives: where a one-step
     * `cc conftest.c -l<name>` puts them.
     * @return true if linking succeeded, false otherwise.
     */
    bool try_link(const std::filesystem::path& object_file,
                  const std::filesystem::path& executable,
                  const std::string& language = "c",
                  const std::vector<std::string>& extra_linkopts = {},
                  const std::vector<std::string>& libraries = {});

    /**
     * @brief Try to compile and link code (without running).
     * @param code Source code to compile and link.
     * @param language Language of the code ("c" or "cpp").
     * @param extra_copts Additional compiler flags appended after toolchain
     * flags.
     * @param extra_linkopts Additional linker flags appended after toolchain
     * flags.
     * @return true if compilation and linking succeeded, false otherwise.
     */
    bool try_compile_and_link(
        const std::string& code, const std::string& language = "c",
        const std::vector<std::string>& extra_copts = {},
        const std::vector<std::string>& extra_linkopts = {});

    /**
     * @brief Try to compile and link code with a specific library.
     * @param code Source code to compile and link.
     * @param library Library name (without -l prefix) to link against.
     * @param language Language of the code ("c" or "cpp").
     * @param extra_copts Additional compiler flags appended after toolchain
     * flags.
     * @param extra_linkopts Additional linker flags appended after toolchain
     * flags.
     * @return true if compilation and linking succeeded, false otherwise.
     */
    bool try_compile_and_link_with_lib(
        const std::string& code, const std::string& library,
        const std::string& language = "c",
        const std::vector<std::string>& extra_copts = {},
        const std::vector<std::string>& extra_linkopts = {});

    /**
     * @brief Strip warning-as-error promotions from a flag list. Removes
     *        -Werror family (gcc/clang) AND /WX plus /we<num> (MSVC /
     *        clang-cl) regardless of the active compiler, so probes
     *        behave identically across toolchains. Safe for both compile
     *        and link flag lists.
     */
    std::vector<std::string> filter_error_flags(
        const std::vector<std::string>& flags);

    /**
     * @brief Replace a sentinel marker in a flags vector with replacement
     * flags.
     * @param flags The flags vector potentially containing the marker.
     * @param marker The sentinel string to find and replace.
     * @param replacement Flags to insert at the marker position.
     * @return New flags vector with marker replaced (or removed if replacement
     *         is empty).
     */
    static std::vector<std::string> replace_marker(
        const std::vector<std::string>& flags, const char* marker,
        const std::vector<std::string>& replacement);

    /**
     * @brief Get compiler command and flags for a language.
     *
     * The target's copts, then per-check copts, replace the copts marker at
     * the toolchain-determined position for user compile flags, matching
     * cc_library behavior.  Warnings-as-errors flags are filtered from the
     * toolchain's flags only.
     *
     * @param language Language ("c" or "cpp").
     * @param extra_copts Per-check compiler flags, after the target's.
     * @return Vector of compiler command parts (compiler path followed by
     * flags).
     */
    std::vector<std::string> get_compiler_and_flags(
        const std::string& language,
        const std::vector<std::string>& extra_copts = {});

    /**
     * @brief Get the link flags alone, with no compiler path or compile flags.
     *
     * This is the linker's own command line (built from
     * ACTION_NAMES.cpp_link_executable), with the linkopts marker replaced by
     * the per-check linkopts and any toolchain-supplied output flag dropped
     * (the checker names the output itself). Compile and link flags are kept
     * separate because MSVC cannot accept them interleaved -- see
     * append_msvc_link_block.
     *
     * @param language Language ("c" or "cpp").
     * @param extra_linkopts Per-check linker flags that replace the linkopts
     *                       marker.
     * @return Vector of link flags.
     */
    std::vector<std::string> get_link_only_flags(
        const std::string& language,
        const std::vector<std::string>& extra_linkopts = {});

    /** @brief The link flags before and after a link's inputs. */
    struct LinkFlags {
        std::vector<std::string> before_inputs;
        std::vector<std::string> after_inputs;
    };

    /**
     * @brief get_link_only_flags, split at the link inputs marker.
     * @param language Language ("c" or "cpp").
     * @param extra_linkopts Per-check linker flags, in place of the linkopts
     *                       marker.
     * @return The flags before the inputs marker and those after it.
     */
    LinkFlags get_link_flags_around_inputs(
        const std::string& language,
        const std::vector<std::string>& extra_linkopts = {});

    /**
     * @brief Append the cc_deps archives and link flags
     * (Config::link_libraries) to a link command, after the probe's object and
     * the -l<library> under test, or to cl's `/link` block.
     */
    void append_link_libraries(std::vector<std::string>& cmd);

    /**
     * @brief `-L<dir>` (`/LIBPATH:<dir>` for cl) for the directory of every
     * cc_deps archive, so a `-l<name>` under test (AC_CHECK_LIB) resolves to
     * the dependency's lib<name>.a by name, as it would with the library
     * installed; the archive itself is still passed by path.
     */
    std::vector<std::string> library_search_flags(bool msvc) const;

    /**
     * @brief Append the trailing `/link` block to a cl.exe command line.
     *
     * cl hands everything after `/link` to link.exe, so this must be called
     * last, once @p cmd is complete through the source file and any bare
     * `.lib` arguments. Without it the linker's flags are parsed as *compiler*
     * options and never reach the linker: most are silently ignored, and
     * /D-prefixed ones such as /DEFAULTLIB:foo.lib are absorbed as
     * preprocessor defines with no diagnostic at all.
     *
     * The cc_deps inputs come first, so that a conflicting per-check linkopt
     * follows a dependency's; their response files (`@<file>`) go last.
     *
     * @param cmd The command line to append to.
     * @param language Language ("c" or "cpp").
     * @param extra_linkopts Per-check linker flags that replace the linkopts
     *                       marker.
     */
    void append_msvc_link_block(
        std::vector<std::string>& cmd, const std::string& language,
        const std::vector<std::string>& extra_linkopts = {});

    /**
     * @brief Get file extension for a language.
     * @param language Language ("c" or "cpp").
     * @return File extension (".c" or ".cpp").
     */
    std::string get_file_extension(const std::string& language);

    /**
     * @brief Get #define statements from all successful AC_DEFINE checks
     * processed so far.
     * @return String containing #define statements for all previous defines,
     *         to be prepended to compilation test code.
     */
    std::string get_defines_from_previous_checks() const;

    /**
     * @brief Find compile-time constant value using static_assert binary
     * search.
     * @param base_code_template Code template with {value} placeholder for
     * static_assert.
     * @param language Language of the code ("c" or "cpp").
     * @return The value that makes static_assert pass, or std::nullopt if none
     * found.
     */
    std::optional<int> find_compile_time_value_with_static_assert(
        const std::string& base_code_template, const std::string& language,
        const std::vector<std::string>& extra_copts = {});

    /**
     * @brief Find compile-time constant value using binary search .
     * @param base_code_template Code template with {$EXPR} and {lhs} < {rhs}
     * @language language Language of the code ("c" or "cpp").
     * @param search_begin search begin (inclusive), default -1024
     * @param search_end search end (inclusive), default 1024
     * @param extra_copts Additional compiler flags appended after toolchain
     * flags for every probe in the binary-search loop.
     * @return The value of $EXPR evaluate, throw exception
     *         if $EXPR is not valid or out of search range
     * */
    std::optional<int> find_compile_time_int_bisect(
        const std::string& base_code_template, const std::string& language,
        const int search_begin = -1024, const int search_end = 1024,
        const std::vector<std::string>& extra_copts = {});

    /**
     * @brief Resolve compile_defines from check and build #define
     * statements.
     * @param check The check that may have compile_defines.
     * @return String containing #define statements for compile_defines,
     *         or empty string if no compile_defines specified.
     */
    std::string resolve_compile_defines(const Check& check) const;

    /**
     * @brief Decode a JSON-encoded CheckResult value into the text a probe
     * should see after `#define NAME`.
     *
     * Strings yield their content, numbers their literal, booleans
     * `true`/`false`; values that are not JSON (legacy files) are returned
     * unchanged.
     */
    static std::string decode_result_value(const std::string& value);
};

}  // namespace rules_cc_autoconf
