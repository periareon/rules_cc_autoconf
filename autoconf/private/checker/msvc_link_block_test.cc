// A one-step MSVC link probe passes the cc_deps archives and link flags after
// /link.
//
// Before /link, cl parses a linker flag as a compiler option, and the linker
// never sees it.
//
// A fake cl stands in for the toolchain.  It insists on the cc_deps inputs
// after /link, in order, ahead of the toolchain's link flags and the per-check
// linkopts, and the cc_deps response files last.
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <optional>
#include <string>
#include <vector>

#include "autoconf/private/checker/check.h"
#include "autoconf/private/checker/check_runner.h"
#include "autoconf/private/checker/config.h"
#include "tools/json/json.h"

using rules_cc_autoconf::Check;
using rules_cc_autoconf::CheckRunner;
using rules_cc_autoconf::Config;

namespace {

const char* kFakeCl = R"(#!/bin/sh
exe=""
while [ $# -gt 0 ] && [ "$1" != /link ]; do
    case "$1" in
        /Fe*) exe="${1#/Fe}" ;;
        -defaultlib:* | /INCLUDE:* | lib/dep.lib | obj/dep.obj | @*)
            echo "before /link: $1" >&2
            exit 1
            ;;
    esac
    shift
done
[ "$*" = "$FAKE_CL_LINK_BLOCK" ] || {
    echo "expected: $FAKE_CL_LINK_BLOCK" >&2
    echo "actual:   $*" >&2
    exit 1
}
: > "$exe"
)";

std::filesystem::path temp_dir() {
    const char* env = std::getenv("TEST_TMPDIR");
    std::filesystem::path dir = env ? std::filesystem::path(env)
                                    : std::filesystem::temp_directory_path();
    dir /= "msvc_link_block_test";
    std::filesystem::create_directories(dir);
    return dir;
}

int run(const Config& config, const std::filesystem::path& dir,
        const nlohmann::json& check_json) {
    const std::string name = check_json["name"].get<std::string>();
    std::optional<Check> check = Check::from_json(&check_json);
    if (!check) {
        std::cerr << "FAILED: " << name << " did not parse" << std::endl;
        return 1;
    }
    CheckRunner runner(config);
    runner.set_source_id(name, dir);
    if (!runner.run_check(*check).success) {
        std::cerr << "FAILED: " << name << " answered no" << std::endl;
        return 1;
    }
    std::cout << "msvc_link_block_test: " << name << "... PASSED" << std::endl;
    return 0;
}

}  // namespace

int main() {
#ifdef _WIN32
    std::cout << "msvc_link_block_test: skipped on Windows (the fake compiler "
                 "is a shell script)"
              << std::endl;
    return 0;
#else
    const std::filesystem::path dir = temp_dir();
    const std::filesystem::path compiler = dir / "fake-cl";
    {
        std::ofstream out(compiler);
        out << kFakeCl;
    }
    std::filesystem::permissions(compiler,
                                 std::filesystem::perms::owner_exec |
                                     std::filesystem::perms::owner_read |
                                     std::filesystem::perms::owner_write);

    const nlohmann::json link_check = {
        {"name", "ac_cv_link"},
        {"type", "link"},
        {"language", "c"},
        {"define", "HAVE_LINK"},
        {"linkopts", {"/DEFAULTLIB:check.lib"}},
        {"code", "int main(void) { return 0; }\n"},
    };
    const nlohmann::json library_check = {
        {"name", "ac_cv_lib_foo_foo"},
        {"type", "lib"},
        {"library", "foo"},
        {"language", "c"},
        {"define", "HAVE_LIBFOO"},
        {"code", "int main(void) { return 0; }\n"},
    };

    Config config;
    config.c_compiler = compiler.string();
    config.compiler_type = "msvc-cl";
    config.c_link_flags = {"/MACHINE:X64", "@toolchain.rsp",
                           "{rules_cc_autoconf:linkopts}"};
    config.link_libraries = {"lib/dep.lib", "-defaultlib:dep_a.lib",
                             "@lib/dep.rsp", "/INCLUDE:dep_symbol",
                             "obj/dep.obj"};
    const std::string inputs =
        "/link lib/dep.lib -defaultlib:dep_a.lib /INCLUDE:dep_symbol "
        "obj/dep.obj";

    int failures = 0;
    setenv("FAKE_CL_LINK_BLOCK",
           (inputs + " /MACHINE:X64 @toolchain.rsp /DEFAULTLIB:check.lib "
                     "/LIBPATH:lib @lib/dep.rsp")
               .c_str(),
           1);
    failures += run(config, dir, link_check);
    setenv("FAKE_CL_LINK_BLOCK",
           (inputs + " /MACHINE:X64 @toolchain.rsp /LIBPATH:lib @lib/dep.rsp")
               .c_str(),
           1);
    failures += run(config, dir, library_check);
    return failures == 0 ? 0 : 1;
#endif
}
