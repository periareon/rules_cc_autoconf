// A library check (AC_CHECK_LIB) compiles and links in two steps, like the
// other link probes, and the -l<library> under test follows the object.
//
// A fake compiler stands in for the toolchain: its compile step rejects a
// link-only flag, as hermetic-llvm's did in effect (its link flags carry a
// -resource-dir without clang's builtin headers, so a one-step
// `cc <compile flags> <link flags> conftest.c -lcrypt` could not find
// <limits.h>), and its link step insists on that flag and on -l<library>
// after the object.
//
// The link step also insists on the order of rules_cc's link: the toolchain's
// flags up to the inputs marker, the inputs (the object, the -l<library>,
// the cc_deps archives), then --linkopt, the per-check linkopts and the
// toolchain's as-needed default libraries, which GNU ld drops when nothing
// before them needs them.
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
using rules_cc_autoconf::CheckRunner;
using rules_cc_autoconf::Config;

namespace {

const char* kFakeCompiler = R"(#!/bin/sh
# Fake cc: a compile step (-c) must not see the link-only flag.  A link step
# must see, in this order: the link-only flag, the object, the library
# probe's -lfoo, libdep.a, -Wl,--global, the link probe's -Wl,--per-check,
# -ldefault; and no marker.
log="$FAKE_CC_LOG"
echo "$@" >> "$log"
out=""
compile=0
i=0
link_flag=0 object=0 library=0 archive=0 global=0 per_check=0 default=0
previous=""
for argument in "$@"; do
    i=$((i + 1))
    case "$argument" in
        -c) compile=1 ;;
        *"{rules_cc_autoconf:"*) exit 1 ;;
        -Wl,--link-only-flag) link_flag=$i ;;
        *.o) object=$i ;;
        -lfoo) library=$i ;;
        */libdep.a) archive=$i ;;
        -Wl,--global) global=$i ;;
        -Wl,--per-check) per_check=$i ;;
        -ldefault) default=$i ;;
    esac
    [ "$previous" = "-o" ] && out="$argument"
    previous="$argument"
done
if [ "$compile" = 1 ]; then
    [ "$link_flag" = 0 ] || exit 1
    : > "$out"
    exit 0
fi
# Each in order after the one before; 0 (absent) fails.
in_order() {
    last=0
    for position in "$@"; do
        [ "$position" -gt "$last" ] || exit 1
        last=$position
    done
}
case "$out" in
    *ac_cv_lib_foo_foo*)
        in_order "$link_flag" "$object" "$library" "$archive" "$global" \
            "$default"
        [ "$per_check" = 0 ] || exit 1
        ;;
    *ac_cv_per_check*)
        in_order "$link_flag" "$object" "$archive" "$global" "$per_check" \
            "$default"
        [ "$library" = 0 ] || exit 1
        ;;
    *) exit 1 ;;
esac
: > "$out"
exit 0
)";

std::filesystem::path temp_dir() {
    const char* env = std::getenv("TEST_TMPDIR");
    std::filesystem::path dir = env ? std::filesystem::path(env)
                                    : std::filesystem::temp_directory_path();
    dir /= "library_check_test";
    std::filesystem::create_directories(dir);
    return dir;
}

int count_lines(const std::filesystem::path& path) {
    std::ifstream in(path);
    int lines = 0;
    std::string line;
    while (std::getline(in, line)) ++lines;
    return lines;
}

}  // namespace

int main() {
#ifdef _WIN32
    std::cout << "library_check_test: skipped on Windows (the fake compiler is "
                 "a shell script)"
              << std::endl;
    return 0;
#else
    const std::filesystem::path dir = temp_dir();
    const std::filesystem::path compiler = dir / "fake-cc";
    const std::filesystem::path log = dir / "invocations.log";
    {
        std::ofstream out(compiler);
        out << kFakeCompiler;
    }
    std::filesystem::permissions(compiler,
                                 std::filesystem::perms::owner_exec |
                                     std::filesystem::perms::owner_read |
                                     std::filesystem::perms::owner_write);
    std::filesystem::remove(log);
    setenv("FAKE_CC_LOG", log.string().c_str(), 1);

    Config config;
    config.c_compiler = compiler.string();
    config.c_flags = {"-DCOMPILE_FLAG"};
    config.c_link_flags = {"-Wl,--link-only-flag",
                           "{rules_cc_autoconf:link_inputs}", "-Wl,--global",
                           "{rules_cc_autoconf:linkopts}", "-ldefault"};
    config.compiler_type = "gcc";
    config.link_libraries = {(dir / "libdep.a").string()};

    const nlohmann::json checks_json[] = {
        {
            {"name", "ac_cv_lib_foo_foo"},
            {"type", "lib"},
            {"library", "foo"},
            {"language", "c"},
            {"define", "HAVE_LIBFOO"},
            {"code", "int main(void) { return 0; }\n"},
        },
        {
            {"name", "ac_cv_per_check"},
            {"type", "link"},
            {"language", "c"},
            {"define", "HAVE_PER_CHECK"},
            {"linkopts", {"-Wl,--per-check"}},
            {"code", "int main(void) { return 0; }\n"},
        },
    };

    CheckRunner runner(config);
    int failures = 0;
    for (const nlohmann::json& check_json : checks_json) {
        const std::string name = check_json["name"].get<std::string>();
        std::optional<Check> check = Check::from_json(&check_json);
        if (!check) {
            std::cerr << "FAILED: " << name << " did not parse" << std::endl;
            return 1;
        }
        runner.set_source_id(name, dir);
        if (!runner.run_check(*check).success) {
            std::cerr << "FAILED: " << name << " answered no" << std::endl;
            ++failures;
        }
    }
    const int invocations = count_lines(log);
    if (invocations != 4) {
        std::cerr << "FAILED: expected a compile and a link invocation for "
                     "each probe, got "
                  << invocations << std::endl;
        ++failures;
    }
    if (failures != 0) {
        std::cerr << "Invocations:\n" << std::ifstream(log).rdbuf();
    } else {
        std::cout << "library_check_test: compile then link, in rules_cc's "
                     "link order... PASSED"
                  << std::endl;
    }
    return failures == 0 ? 0 : 1;
#endif
}
