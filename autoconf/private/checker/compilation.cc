#include <algorithm>
#include <cctype>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <sstream>
#include <string_view>
#include <system_error>

#ifdef _WIN32
#include <windows.h>
#endif

#include "autoconf/private/checker/check_runner.h"
#include "autoconf/private/checker/debug_logger.h"
#include "autoconf/private/checker/process.h"
#include "autoconf/private/common/file_util.h"

namespace rules_cc_autoconf {

constexpr const char* kCoptsMarker = "{rules_cc_autoconf:copts}";
constexpr const char* kLinkoptsMarker = "{rules_cc_autoconf:linkopts}";
constexpr const char* kLinkInputsMarker = "{rules_cc_autoconf:link_inputs}";

namespace {

#ifdef _WIN32
/**
 * @brief Convert a long path to Windows 8.3 short path format (no spaces).
 *
 * This function is used to avoid issues with cmd.exe when paths contain spaces.
 * If conversion fails, returns the original path wrapped in quotes.
 *
 * @param long_path The long path to convert.
 * @return The short path (8.3 format) or quoted original path if conversion
 * fails.
 */
std::string get_short_path(const std::string& long_path) {
    // cmd.exe accepts forward slashes in an absolute program path such as
    // `C:/.../cl.exe`, but parses a relative one such as
    // `external/<repo>/bin/clang.exe` (hermetic toolchains) as the command
    // `external` followed by switches: "'external' is not recognized as an
    // internal or external command". Use backslashes throughout.
    std::string path = long_path;
    std::replace(path.begin(), path.end(), '/', '\\');

    // Get the required buffer size
    DWORD length = GetShortPathNameA(path.c_str(), nullptr, 0);
    if (length == 0) {
        // If conversion fails, return original path quoted
        return "\"" + path + "\"";
    }

    // Get the short path
    std::vector<char> buffer(length);
    DWORD result = GetShortPathNameA(path.c_str(), buffer.data(), length);
    if (result == 0 || result >= length) {
        // If conversion fails, return original path quoted
        return "\"" + path + "\"";
    }

    return std::string(buffer.data());
}
#endif

/**
 * @brief Quote an argument if it contains spaces.
 *
 * On Windows, uses double quotes. On Unix, uses single quotes.
 * This prevents command-line parsing issues when paths or arguments contain
 * spaces.
 *
 * @param arg The argument string to potentially quote.
 * @return The quoted argument if it contains spaces, otherwise the original
 * argument.
 */
std::string quote_if_needed(const std::string& arg) {
#ifdef _WIN32
    if (arg.find_first_of(" \t()&|<>^") != std::string::npos) {
        return "\"" + arg + "\"";
    }
#else
    if (arg.find_first_of(" \t()|&;<>$`*?[]{}!#~'\"\\") != std::string::npos) {
        std::string quoted = "'";
        for (char c : arg) {
            if (c == '\'') {
                quoted += "'\\''";
            } else {
                quoted += c;
            }
        }
        quoted += "'";
        return quoted;
    }
#endif
    return arg;
}

/**
 * @brief Sanitize a define name for use in filenames.
 *
 * Replaces invalid filesystem characters with underscores to create a safe
 * filename from a define name.
 *
 * @param define_name The define name to sanitize.
 * @return A sanitized string safe for use in filenames.
 */
std::string sanitize_for_filename(const std::string& define_name) {
    std::string result = define_name;
    for (char& c : result) {
        if (c == '/' || c == '\\' || c == ':' || c == '*' || c == '?' ||
            c == '"' || c == '<' || c == '>' || c == '|') {
            c = '_';
        }
    }
    return result;
}

/**
 * @brief Check if a language string refers to C++.
 */
bool is_cpp(const std::string& language) {
    return language == "cpp" || language == "c++";
}

/**
 * @brief Match an MSVC linker output option: /OUT:, -out:, /Out: and so on.
 *
 * MSVC options take either `/` or `-` as the leading character and are
 * case-insensitive.
 */
bool is_msvc_output_flag(std::string_view arg) {
    constexpr std::string_view kOut = "OUT:";
    if (arg.size() <= kOut.size()) return false;
    if (arg[0] != '/' && arg[0] != '-') return false;
    return std::equal(
        kOut.begin(), kOut.end(), arg.begin() + 1, [](char upper, char c) {
            return upper == std::toupper(static_cast<unsigned char>(c));
        });
}

/**
 * @brief Build a shell command string from a vector of arguments.
 *
 * On Windows, the first argument (compiler/linker path) is converted to
 * 8.3 short path format. All arguments with spaces are quoted.
 *
 * @param cmd Vector of command parts (program + arguments).
 * @return The assembled shell command string.
 */
std::string build_command_string(const std::vector<std::string>& cmd) {
    std::stringstream cmd_str;
    for (size_t i = 0; i < cmd.size(); ++i) {
        if (i > 0) cmd_str << " ";
        if (i == 0) {
#ifdef _WIN32
            cmd_str << get_short_path(cmd[i]);
#else
            cmd_str << quote_if_needed(cmd[i]);
#endif
        } else {
            cmd_str << quote_if_needed(cmd[i]);
        }
    }
    return cmd_str.str();
}

/**
 * @brief Execute a compiler command, optionally suppressing output.
 *
 * If verbose debug is not enabled, stdout and stderr are redirected to
 * /dev/null (or NUL on Windows).
 *
 * @param label A label for debug logging (e.g., "compile", "link").
 * @param cmd Vector of command parts.
 * @return The process exit code.
 */
int run_command(const std::string& label, const std::vector<std::string>& cmd) {
    const bool quiet = !DebugLogger::is_verbose_debug_enabled();
#ifdef _WIN32
    std::string full_cmd = build_command_string(cmd);
    if (quiet) {
        full_cmd += " >NUL 2>&1";
    }
    DebugLogger::debug("Executing " + label + " command: " + full_cmd);
    return std::system(full_cmd.c_str());
#else
    if (!quiet) {
        DebugLogger::debug("Executing " + label +
                           " command: " + build_command_string(cmd));
    }
    return run_process(cmd, quiet ? "/dev/null" : "", quiet ? "/dev/null" : "");
#endif
}

/**
 * @brief RAII helper for managing build artifacts (source, object, executable).
 *
 * Files are written into the provided directory (next to the check JSON file)
 * using a globally unique name derived from the check JSON filename. Build
 * artifacts are cleaned up on destruction.
 */
struct BuildDir {
    std::filesystem::path dir;
    std::string safe_id;

    /**
     * @brief Create a build dir context.
     * @param unique_id An identifier used in filenames (derived from check JSON
     *                  filename, e.g. "ac_cv_header_stdio_h.check.conftest").
     * @param base_dir Directory to write files into (parent of the check JSON).
     */
    BuildDir(const std::string& unique_id,
             const std::filesystem::path& base_dir)
        : dir(base_dir), safe_id(sanitize_for_filename(unique_id)) {}

    ~BuildDir() {
        std::error_code ec;
        file_remove(dir / (safe_id + ".c"), ec);
        file_remove(dir / (safe_id + ".cpp"), ec);
        file_remove(dir / (safe_id + ".o"), ec);
        file_remove(dir / (safe_id + ".obj"), ec);
        file_remove(dir / (safe_id + ".exe"), ec);
        // The toolchain's /DEBUG reaches link.exe now that MSVC probes emit a
        // /link block, so a probe leaves debug artifacts alongside the exe.
        file_remove(dir / (safe_id + ".pdb"), ec);
        file_remove(dir / (safe_id + ".ilk"), ec);
        file_remove(dir / safe_id, ec);
    }

    /**
     * @brief Write source code to a file inside the build directory.
     *
     * Written in binary mode: the compiler sees the program byte for byte as
     * the check spelled it.  A text-mode stream on Windows turned each CRLF of
     * a program taken from a CRLF checkout into CR CR LF, which cl reads as a
     * "Mac format" file and across which a backslash-newline splice fails.
     * @param code The source code to write.
     * @param extension The file extension (e.g., ".c" or ".cpp").
     * @return The path to the written source file, or nullopt on failure.
     */
    std::optional<std::filesystem::path> write_source(
        const std::string& code, const std::string& extension) {
        std::filesystem::path source_file = dir / (safe_id + extension);
        std::ofstream source =
            open_ofstream(source_file, std::ios::out | std::ios::binary);
        if (!source.is_open()) {
            DebugLogger::warn("Failed to create source file");
            return std::nullopt;
        }
        source << code;
        source.close();
        return source_file;
    }

    /** @brief Get the path for an object file. */
    std::filesystem::path object_path(bool msvc) const {
        return dir / (safe_id + (msvc ? ".obj" : ".o"));
    }

    /**
     * @brief The /Fo argument of a one-step MSVC compile and link: the
     * probe's directory, in which cl names the object after its source,
     * object_path(true).  clang-cl, through at least 23.1.7, rejects a /Fo
     * naming a file when a .lib, archive or object is also an input
     * (llvm/llvm-project#232611).  A trailing `/` rather than `\`: a quoted
     * argument (quote_if_needed) ending in `\` escapes its own closing quote.
     */
    std::string msvc_object_dir_flag() const {
        return "/Fo" + (dir.empty() ? std::string(".") : dir.string()) + "/";
    }

    /** @brief Get the path for an executable. */
    std::filesystem::path executable_path() const {
#ifdef _WIN32
        return dir / (safe_id + ".exe");
#else
        return dir / safe_id;
#endif
    }

    // Non-copyable, non-movable
    BuildDir(const BuildDir&) = delete;
    BuildDir& operator=(const BuildDir&) = delete;
};

}  // namespace

std::vector<std::string> CheckRunner::filter_error_flags(
    const std::vector<std::string>& flags) {
    // Strip warning-as-error promotions in BOTH dialects regardless of the
    // active compiler — clang-cl accepts both /WX and -Werror; the Bazel
    // toolchain may inject either. Filtering universally keeps probe
    // behavior identical across compilers.
    std::vector<std::string> filtered;
    filtered.reserve(flags.size());
    for (const std::string& flag : flags) {
        // gcc/clang: -Werror, -Werror=all, -Werror=<name>
        if (flag == "-Werror" || flag == "-Werror=all") continue;
        if (flag.rfind("-Werror=", 0) == 0) continue;
        // MSVC/clang-cl: /WX (all-as-error), /we<num> (single-as-error).
        // Preserve /WX- (explicit disable) — it's not a promotion.
        if (flag == "/WX") continue;
        if (flag.rfind("/we", 0) == 0 && flag.size() > 3 &&
            std::isdigit(static_cast<unsigned char>(flag[3]))) {
            continue;
        }
        // Clang-only warning that breaks the K&R probe prototype.
        if (flag == "-Wincompatible-library-redeclaration") continue;
        filtered.push_back(flag);
    }
    return filtered;
}

std::vector<std::string> CheckRunner::replace_marker(
    const std::vector<std::string>& flags, const char* marker,
    const std::vector<std::string>& replacement) {
    std::vector<std::string> result;
    for (const auto& flag : flags) {
        if (flag == marker) {
            result.insert(result.end(), replacement.begin(), replacement.end());
        } else {
            result.push_back(flag);
        }
    }
    return result;
}

std::vector<std::string> CheckRunner::get_compiler_and_flags(
    const std::string& language, const std::vector<std::string>& extra_copts) {
    const bool cpp = is_cpp(language);
    const std::string& compiler =
        cpp ? config_.cpp_compiler : config_.c_compiler;
    DebugLogger::debug(std::string(cpp ? "C++" : "C") + " compiler path: [" +
                       compiler + "]");

    std::vector<std::string> cmd{compiler};
    auto filtered =
        filter_error_flags(cpp ? config_.cpp_flags : config_.c_flags);
    std::vector<std::string> copts =
        cpp ? config_.cpp_target_flags : config_.c_target_flags;
    copts.insert(copts.end(), extra_copts.begin(), extra_copts.end());
    auto processed = replace_marker(filtered, kCoptsMarker, copts);
    cmd.insert(cmd.end(), processed.begin(), processed.end());
    if (is_msvc_like(config_.compiler_type)) {
        // Probes must see the real library symbol, not a compiler builtin.
        // Autoconf's AC_CHECK_FUNC body declares `int f(void)` and calls
        // `f()`; cl.exe treats memcmp/memcpy/fabs/labs/strlen/... as
        // intrinsics whenever /Oi is active -- which /O2 (Bazel's opt mode,
        // and therefore every exec-configuration tool build) switches on
        // -- and rejects that call with C2168 "too few actual parameters
        // for intrinsic function". The probe then reports "no" for a
        // function every CRT has. /Oi- goes last so it wins over any /O2
        // or /Oi earlier in the toolchain or per-check copts; it only
        // affects the throwaway conftest, never the user's build.
        cmd.push_back("/Oi-");
    }
    return cmd;
}

CheckRunner::LinkFlags CheckRunner::get_link_flags_around_inputs(
    const std::string& language,
    const std::vector<std::string>& extra_linkopts) {
    const std::vector<std::string>& toolchain_flags =
        is_cpp(language) ? config_.cpp_link_flags : config_.c_link_flags;
    // The inputs go where rules_cc's link puts its own: at the start of
    // user_link_flags, so that --linkopt, the per-check linkopts and the
    // toolchain's as-needed default libraries (-lstdc++, -lm) follow them.
    // GNU ld, and gold with static archives, drop a library that nothing
    // before it needs.
    auto split = std::find(toolchain_flags.begin(), toolchain_flags.end(),
                           kLinkInputsMarker);
    LinkFlags flags;
    flags.before_inputs =
        replace_marker(filter_error_flags({toolchain_flags.begin(), split}),
                       kLinkoptsMarker, extra_linkopts);
    if (split != toolchain_flags.end()) {
        flags.after_inputs = replace_marker(
            filter_error_flags({std::next(split), toolchain_flags.end()}),
            kLinkoptsMarker, extra_linkopts);
    }
    // The checker owns the output path -- /Fe in the one-step MSVC probe,
    // the /OUT: try_link appends itself, -o everywhere else -- so a toolchain
    // /OUT: could only fight with it. Bazel emits none today (no output file
    // is set); dropping it here rather than at one call site keeps the rule
    // true for every path that links.
    for (std::vector<std::string>* part :
         {&flags.before_inputs, &flags.after_inputs}) {
        part->erase(
            std::remove_if(part->begin(), part->end(), is_msvc_output_flag),
            part->end());
    }
    return flags;
}

std::vector<std::string> CheckRunner::get_link_only_flags(
    const std::string& language,
    const std::vector<std::string>& extra_linkopts) {
    LinkFlags flags = get_link_flags_around_inputs(language, extra_linkopts);
    flags.before_inputs.insert(flags.before_inputs.end(),
                               flags.after_inputs.begin(),
                               flags.after_inputs.end());
    return std::move(flags.before_inputs);
}

void CheckRunner::append_link_libraries(std::vector<std::string>& cmd) {
    cmd.insert(cmd.end(), config_.link_libraries.begin(),
               config_.link_libraries.end());
}

std::vector<std::string> CheckRunner::library_search_flags(bool msvc) const {
    std::vector<std::string> flags;
    for (const std::string& item : config_.link_libraries) {
        const std::filesystem::path path(item);
        const std::string extension = path.extension().string();
        if (extension != ".a" && extension != ".lib" && extension != ".so" &&
            extension != ".dylib") {
            continue;  // a link flag, not an archive
        }
        const std::string dir = path.parent_path().string();
        if (dir.empty()) continue;
        const std::string flag = (msvc ? "/LIBPATH:" : "-L") + dir;
        if (std::find(flags.begin(), flags.end(), flag) == flags.end()) {
            flags.push_back(flag);
        }
    }
    return flags;
}

void CheckRunner::append_msvc_link_block(
    std::vector<std::string>& cmd, const std::string& language,
    const std::vector<std::string>& extra_linkopts) {
    std::vector<std::string> link_flags;
    append_link_libraries(link_flags);
    // A newline in a response file ends clang-cl's /link block, so the
    // cc_deps' response files go after the other flags.
    const auto first_response_file = std::stable_partition(
        link_flags.begin(), link_flags.end(),
        [](const std::string& flag) { return flag.rfind('@', 0) != 0; });
    const std::vector<std::string> response_files(first_response_file,
                                                  link_flags.end());
    link_flags.erase(first_response_file, link_flags.end());
    const std::vector<std::string> toolchain =
        get_link_only_flags(language, extra_linkopts);
    link_flags.insert(link_flags.end(), toolchain.begin(), toolchain.end());
    const std::vector<std::string> search = library_search_flags(true);
    link_flags.insert(link_flags.end(), search.begin(), search.end());
    link_flags.insert(link_flags.end(), response_files.begin(),
                      response_files.end());
    if (link_flags.empty()) return;
    cmd.push_back("/link");
    cmd.insert(cmd.end(), std::make_move_iterator(link_flags.begin()),
               std::make_move_iterator(link_flags.end()));
}

std::string CheckRunner::get_file_extension(const std::string& language) {
    return is_cpp(language) ? ".cpp" : ".c";
}

bool CheckRunner::try_compile(const std::string& code,
                              const std::string& language,
                              const std::vector<std::string>& extra_copts) {
    BuildDir tmp(source_id_, source_dir_);
    std::optional<std::filesystem::path> source_file =
        tmp.write_source(code, get_file_extension(language));
    if (!source_file) return false;

    std::vector<std::string> cmd =
        get_compiler_and_flags(language, extra_copts);
    bool msvc = is_msvc_like(config_.compiler_type);

    if (msvc) {
        cmd.push_back("/c");
        cmd.push_back("/Fo" + tmp.object_path(true).string());
        cmd.push_back(source_file->string());
    } else {
        cmd.push_back("-c");
        cmd.push_back(source_file->string());
        cmd.push_back("-o");
        cmd.push_back(tmp.object_path(false).string());
    }

    return run_command("compile", cmd) == 0;
}

bool CheckRunner::try_link(const std::filesystem::path& object_file,
                           const std::filesystem::path& executable,
                           const std::string& language,
                           const std::vector<std::string>& extra_linkopts,
                           const std::vector<std::string>& libraries) {
    std::vector<std::string> cmd;
    bool msvc = is_msvc_like(config_.compiler_type);

    if (msvc) {
        cmd.push_back(config_.linker);
        DebugLogger::debug("Linker tool path: [" + config_.linker + "]");
        auto link_flags = get_link_only_flags(language, extra_linkopts);
        cmd.insert(cmd.end(), link_flags.begin(), link_flags.end());
        cmd.push_back("/OUT:" + executable.string());
        cmd.push_back(object_file.string());
        for (const std::string& library : libraries) {
            cmd.push_back(library + ".lib");
        }
        append_link_libraries(cmd);
    } else {
        std::string link_tool =
            config_.linker.empty()
                ? (is_cpp(language) ? config_.cpp_compiler : config_.c_compiler)
                : config_.linker;
        if (!config_.linker.empty()) {
            DebugLogger::debug("Linker tool path: [" + config_.linker + "]");
        } else {
            DebugLogger::debug("Using compiler as linker: [" + link_tool + "]");
        }
        cmd.push_back(link_tool);
        // The cc_deps archives' directories: a probe's own `-l<name>` linkopt
        // (lib-link's `-lssl -lcrypto`) resolves to the dependency's archive by
        // name, as check_library's -l<library> does.
        const std::vector<std::string> search = library_search_flags(false);
        cmd.insert(cmd.end(), search.begin(), search.end());
        const LinkFlags link_flags =
            get_link_flags_around_inputs(language, extra_linkopts);
        cmd.insert(cmd.end(), link_flags.before_inputs.begin(),
                   link_flags.before_inputs.end());
        cmd.push_back(object_file.string());
        for (const std::string& library : libraries) {
            cmd.push_back("-l" + library);
        }
        append_link_libraries(cmd);
        cmd.insert(cmd.end(), link_flags.after_inputs.begin(),
                   link_flags.after_inputs.end());
        cmd.push_back("-o");
        cmd.push_back(executable.string());
    }

    return run_command("link", cmd) == 0;
}

bool CheckRunner::try_compile_and_link(
    const std::string& code, const std::string& language,
    const std::vector<std::string>& extra_copts,
    const std::vector<std::string>& extra_linkopts) {
    BuildDir tmp(source_id_, source_dir_);
    std::optional<std::filesystem::path> source_file =
        tmp.write_source(code, get_file_extension(language));
    if (!source_file) return false;

    bool msvc = is_msvc_like(config_.compiler_type);

    if (msvc) {
        // On MSVC, compile and link in one cl.exe invocation. Using cl.exe
        // directly (instead of separate cl.exe /c + link.exe) ensures that
        // the CRT default libraries are linked, as they are for configure's
        // own `cl conftest.c` probes.
        // Link flags are held back for the trailing /link block rather than
        // mixed in with the compile flags -- see append_msvc_link_block.
        std::vector<std::string> cmd =
            get_compiler_and_flags(language, extra_copts);
        std::filesystem::path exe = tmp.executable_path();
        cmd.push_back("/Fe" + exe.string());
        // Without /Fo, cl writes the intermediate object into the current
        // working directory -- the execroot, which every configuration shares
        // -- under a name derived from the source basename. safe_id is the
        // same for a given check in every configuration, so two configurations
        // running that check concurrently race on one path and one of them
        // fails with LNK1181 or C1083. A failed probe is indistinguishable
        // from an absent feature, so the check silently reports "no".
        cmd.push_back(tmp.msvc_object_dir_flag());
        cmd.push_back(source_file->string());
        append_msvc_link_block(cmd, language, extra_linkopts);
        return run_command("compile and link", cmd) == 0;
    }

    // GCC/Clang: compile then link separately
    std::vector<std::string> cmd =
        get_compiler_and_flags(language, extra_copts);
    std::filesystem::path obj = tmp.object_path(false);

    cmd.push_back("-c");
    cmd.push_back(source_file->string());
    cmd.push_back("-o");
    cmd.push_back(obj.string());

    if (run_command("compile", cmd) != 0) {
        DebugLogger::warn("Compilation failed");
        return false;
    }

    // Step 2: Link
    std::filesystem::path exe = tmp.executable_path();
    return try_link(obj, exe, language, extra_linkopts);
}

bool CheckRunner::try_compile_and_link_with_lib(
    const std::string& code, const std::string& library,
    const std::string& language, const std::vector<std::string>& extra_copts,
    const std::vector<std::string>& extra_linkopts) {
    BuildDir tmp(source_id_, source_dir_);
    std::optional<std::filesystem::path> source_file =
        tmp.write_source(code, get_file_extension(language));
    if (!source_file) return false;

    // Extras go through the marker-substituting helper so -Wno-error=
    // suppressions stay after any caller-supplied -Werror=… (last-wins).
    std::vector<std::string> cmd =
        get_compiler_and_flags(language, extra_copts);

    if (is_msvc_like(config_.compiler_type)) {
        // Shaped like try_compile_and_link: /Fo keeps the intermediate object
        // out of the shared execroot, and the link flags go in the trailing
        // /link block rather than among the compile flags.
        cmd.push_back("/Fe" + tmp.executable_path().string());
        cmd.push_back(tmp.msvc_object_dir_flag());
        cmd.push_back(source_file->string());
        // A bare .lib is a positional input that cl already forwards to the
        // linker, so it stays before /link rather than inside the block.
        cmd.push_back(library + ".lib");
        append_msvc_link_block(cmd, language, extra_linkopts);
        return run_command("compile and link", cmd) == 0;
    }

    // GCC/Clang: compile, then link, as try_compile_and_link does.  One
    // `cc <compile flags> <link flags> conftest.c -l<library>` would put the
    // toolchain's link flags beside its compile flags, and a flag both carry
    // with different values lets the link's win: hermetic-llvm's compile
    // -resource-dir holds clang's builtin headers, its link -resource-dir
    // only compiler-rt, so <limits.h> was not found and every AC_CHECK_LIB
    // answered no there while the function probes, linked in two steps,
    // answered right.
    std::filesystem::path obj = tmp.object_path(false);
    cmd.push_back("-c");
    cmd.push_back(source_file->string());
    cmd.push_back("-o");
    cmd.push_back(obj.string());
    if (run_command("compile", cmd) != 0) {
        DebugLogger::warn("Compilation failed");
        return false;
    }
    return try_link(obj, tmp.executable_path(), language, extra_linkopts,
                    {library});
}

}  // namespace rules_cc_autoconf
