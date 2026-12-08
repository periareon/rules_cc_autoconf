"""C++ compiler options for autoconf tools."""

def cxxopts():
    """Returns a select statement for C++17 compiler options.

    Returns:
        A select statement suitable for use in cc_library or cc_binary cxxopts.
    """
    return select({
        "@rules_cc//cc/compiler:msvc-cl": ["/std:c++17"],
        "//conditions:default": ["-std=c++17"],
    })

def linkopts():
    """Returns a select statement for C++17 link options.

    Links libstdc++fs for GCC, which GCC 8 needs for std::filesystem. Set
    `--@rules_cc_autoconf//tools/cxxopts:link_stdcxxfs=false` for GCC 9 and
    later without libstdc++fs.a.

    Returns:
        A select statement suitable for use in cc_library or cc_binary linkopts.
    """

    return select({
        Label("//tools/cxxopts:gcc_stdcxxfs"): ["-lstdc++fs"],
        Label("//tools/cxxopts:mingw_gcc_stdcxxfs"): ["-lstdc++fs"],
        "//conditions:default": [],
    })
