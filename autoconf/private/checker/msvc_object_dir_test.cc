// A one-step MSVC link probe passes /Fo the probe's directory, not the
// object's path.
//
// clang-cl, through at least 23.1.7, rejects /Fo<file> when the command has
// another input beside the source -- a cc_deps archive, or the <library>.lib
// of AC_CHECK_LIB -- with "cannot specify '/Fo...' when compiling multiple
// source files" (llvm/llvm-project#232611), and the probe answers no.
//
// A fake clang-cl stands in for the toolchain: it counts the source and
// libraries before /link as inputs and applies that rule, requires the
// probe's library among them, and requires /Fo to name the probe's own
// directory, so the object stays out of the shared execroot.
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <string>

#include "autoconf/private/checker/check.h"
#include "autoconf/private/checker/check_runner.h"
#include "autoconf/private/checker/config.h"
#include "tools/json/json.h"

using rules_cc_autoconf::Check;
using rules_cc_autoconf::CheckResult;
using rules_cc_autoconf::CheckRunner;
using rules_cc_autoconf::Config;

namespace {

const char* kFakeClangCl = R"(#!/bin/sh
exe=""
fo=""
inputs=0
library=0
for argument in "$@"; do
    case "$argument" in
        /link) break ;;
        *.c | *.lib)
            inputs=$((inputs + 1))
            [ "$argument" = "$FAKE_CL_LIB" ] && library=1
            ;;
        /Fe*) exe="${argument#/Fe}" ;;
        /Fo*) fo="${argument#/Fo}" ;;
    esac
done
case "$fo" in
    */) ;;
    *)
        if [ "$inputs" -gt 1 ]; then
            echo "error: cannot specify '/Fo$fo' when compiling multiple source files" >&2
            exit 1
        fi
        ;;
esac
[ "$library" = 1 ] || exit 1
[ "$fo" = "$FAKE_CL_DIR/" ] || exit 1
: > "$exe"
exit 0
)";

std::filesystem::path temp_dir() {
    const char* env = std::getenv("TEST_TMPDIR");
    std::filesystem::path dir = env ? std::filesystem::path(env)
                                    : std::filesystem::temp_directory_path();
    dir /= "msvc_object_dir_test";
    std::filesystem::create_directories(dir);
    return dir;
}

int run(CheckRunner& runner, const nlohmann::json& check_json,
        const std::string& what) {
    std::optional<Check> check = Check::from_json(&check_json);
    if (!check) {
        std::cerr << "FAILED: the " << what << " check did not parse"
                  << std::endl;
        return 1;
    }
    const CheckResult result = runner.run_check(*check);
    if (!result.success) {
        std::cerr << "FAILED: the " << what
                  << " probe answered no; /Fo named a file beside another "
                     "input or not the probe's directory, or the library was "
                     "missing"
                  << std::endl;
        return 1;
    }
    std::cout << "msvc_object_dir_test: " << what
              << " probe, /Fo names the directory... PASSED" << std::endl;
    return 0;
}

}  // namespace

int main() {
#ifdef _WIN32
    std::cout << "msvc_object_dir_test: skipped on Windows (the fake compiler "
                 "is a shell script)"
              << std::endl;
    return 0;
#else
    const std::filesystem::path dir = temp_dir();
    const std::filesystem::path compiler = dir / "fake-clang-cl";
    {
        std::ofstream out(compiler);
        out << kFakeClangCl;
    }
    std::filesystem::permissions(compiler,
                                 std::filesystem::perms::owner_exec |
                                     std::filesystem::perms::owner_read |
                                     std::filesystem::perms::owner_write);
    setenv("FAKE_CL_DIR", dir.string().c_str(), 1);

    Config config;
    config.c_compiler = compiler.string();
    config.compiler_type = "clang-cl";

    int failures = 0;
    {
        Config with_deps = config;
        const std::string dep = (dir / "dep.lib").string();
        with_deps.link_libraries = {dep};
        setenv("FAKE_CL_LIB", dep.c_str(), 1);
        CheckRunner runner(with_deps);
        runner.set_source_id("msvc_object_dir_test", dir);
        failures += run(runner,
                        {
                            {"name", "ac_cv_link_test"},
                            {"type", "link"},
                            {"language", "c"},
                            {"define", "HAVE_LINK"},
                            {"code", "int main(void) { return 0; }\n"},
                        },
                        "link with cc_deps");
    }
    {
        setenv("FAKE_CL_LIB", "foo.lib", 1);
        CheckRunner runner(config);
        runner.set_source_id("msvc_object_dir_test", dir);
        failures += run(runner,
                        {
                            {"name", "ac_cv_lib_foo_foo"},
                            {"type", "lib"},
                            {"library", "foo"},
                            {"language", "c"},
                            {"define", "HAVE_LIBFOO"},
                            {"code", "int main(void) { return 0; }\n"},
                        },
                        "library");
    }
    return failures == 0 ? 0 : 1;
#endif
}
