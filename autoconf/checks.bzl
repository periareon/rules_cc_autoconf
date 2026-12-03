"""# checks

This module provides Bazel macros that mirror GNU Autoconf's behavior.

## Cache Variables, Defines, and Subst Values

Checks (AC_CHECK_FUNC, AC_CHECK_HEADER, etc.) create cache variables by default, following
autoconf's naming convention:
- AC_CHECK_HEADER("foo.h") -> cache variable "ac_cv_header_foo_h"
- AC_CHECK_FUNC("foo") -> cache variable "ac_cv_func_foo"
- AC_CHECK_DECL("foo") -> cache variable "ac_cv_have_decl_foo"

Defines and subst values are created explicitly using AC_DEFINE and AC_SUBST.

## Condition Resolution

When AC_DEFINE or AC_SUBST use a `condition` parameter that references a cache variable
(e.g., `condition="ac_cv_header_foo_h"`), the condition is evaluated as a **truthy check**:

- Condition is `true` if:
  - The cache variable exists (check was run)
  - The check succeeded (success = true)
  - The value is truthy (non-empty string, not "0")

- Condition is `false` if:
  - The cache variable doesn't exist (check wasn't run)
  - The check failed (success = false)
  - The value is falsy (empty string or "0")

If the condition includes a comparison operator (e.g., `condition="ac_cv_header_foo_h==1"`),
it performs value comparison instead of truthy check. A define that produced no
value (`/* #undef X */` in config.h) compares as `0`, as it would in `#if X == 0`;
a substitution whose value is the empty string does not.

Example:
```python
# Check creates cache variable
macros.AC_CHECK_HEADER("alloca.h")
# -> Creates cache variable: "ac_cv_header_alloca_h" with value "1" (if header exists)

# Define with truthy condition
macros.AC_DEFINE(
    "HAVE_ALLOCA_H",
    condition="ac_cv_header_alloca_h",  # Truthy: true if check succeeded and value is truthy
    if_true="1",
    if_false=None,  # Don't define if condition is false
)

# Subst with truthy condition
macros.AC_SUBST(
    "HAVE_ALLOCA_H",
    condition="ac_cv_header_alloca_h",  # Truthy check
    if_true="1",
    if_false="0",  # Always set subst value
)
```

## Default Includes

Default includes used by AC_CHECK_DECL, AC_CHECK_TYPE, etc. when no includes are specified.

GNU Autoconf's AC_INCLUDES_DEFAULT uses #ifdef HAVE_* guards, but that relies on
AC_CHECK_HEADERS_ONCE being called earlier to define those macros. In Bazel, each
compile test runs independently without access to results from other checks, so we
use unconditional includes instead. This matches what would happen on a modern
POSIX system where all the standard headers exist.

See: https://www.gnu.org/savannah-checkouts/gnu/autoconf/manual/autoconf-2.72/autoconf.html#Default-Includes

## Header / includes parameter

Checks that need to include headers (AC_CHECK_DECL, AC_CHECK_TYPE, AC_CHECK_SIZEOF,
AC_CHECK_MEMBER, etc.) take an **`includes`** parameter. **AC_CHECK_FUNC** does not
take includes (standard Autoconf link test only); use **GL_CHECK_FUNCS_ANDROID** (or
other GL_CHECK_FUNCS* in gnulib/macros.bzl) when includes are needed. Both of these forms are
supported:

Use **include directives** as strings, e.g. `"#include <stdlib.h>"` or
`"#include <sys/stat.h>"`, matching Autoconf/gnulib (e.g.
`gl_CHECK_FUNCS_ANDROID([faccessat], [[#include <unistd.h>]])`). The list is
joined with newlines to form the prologue of the test program.

The parameter `headers` is a deprecated alias for `includes`; prefer `includes`.
"""

load("//autoconf/private:check_info.bzl", "make_check")
load("//autoconf/private:condition_utils.bzl", "strip_macro_args")

# Used by AC_CHECK_HEADER (single header name -> #include line)
_AC_INCLUDE_FORMAT_WITH_NEWLINE = "#include <{}>\n"

# Default includes for AC_CHECK_DECL, AC_CHECK_TYPE, etc. (AC_INCLUDES_DEFAULT).
# Exposed as utils.AC_INCLUDES_DEFAULT. All includes use the form #include <foo>.
# See: https://www.gnu.org/savannah-checkouts/gnu/autoconf/manual/autoconf-2.72/autoconf.html#Default-Includes
# Upstream guards the optional headers with the HAVE_*_H results of
# AC_CHECK_INCLUDES_DEFAULT (`#ifdef HAVE_UNISTD_H` and so on).  Those results
# are not visible to a probe here, so `__has_include` -- cl 19.11+, gcc 5+,
# clang -- stands in for them.  Keying on the OS instead would be wrong on
# both sides of Windows: MinGW ships all three headers, MSVC ships
# <sys/types.h> and <sys/stat.h>.  Compilers without `__has_include` get the
# POSIX set unconditionally, as every such compiler is a Unix one.
_AC_INCLUDES_DEFAULT = """\
#include <stdio.h>
#include <stdlib.h>
#include <stddef.h>
#include <string.h>
#include <inttypes.h>
#include <stdint.h>
#if defined __has_include
# if __has_include(<strings.h>)
#  include <strings.h>
# endif
# if __has_include(<sys/types.h>)
#  include <sys/types.h>
# endif
# if __has_include(<sys/stat.h>)
#  include <sys/stat.h>
# endif
# if __has_include(<unistd.h>)
#  include <unistd.h>
# endif
#else
# include <strings.h>
# include <sys/types.h>
# include <sys/stat.h>
# include <unistd.h>
#endif
"""

# AC_LANG_PROGRAM(C) template — used by AC_TRY_COMPILE / AC_TRY_LINK
# and as the base for several other probes.
#
# Source of truth:
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/c.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/c.m4
#   Macro: AC_LANG_PROGRAM(C)
#
# Equivalent to upstream: prologue, then `int main (void) { BODY ;
# return 0; }`. The trailing `;` after BODY is what lets BODY contain
# CPP directives in upstream's macro expansion; we don't need that
# flexibility here, so we emit `BODY\n    return 0;` directly.
_AC_LANG_PROGRAM_TEMPLATE = """\
{}

int main(void) {{
    {}
    return 0;
}}
"""

def _header_code_from_includes(includes_list):
    """Build C header block from list of include directives (e.g. ['#include <stdlib.h>'])."""
    if not includes_list:
        return ""
    return "\n".join([h.strip() for h in includes_list])

def _wrap_bodies_with_includes(includes, code):
    """Wrap main() body/bodies in AC_LANG_PROGRAM with the given includes.

    `code` is one body, a list of bodies (one program per entry, tried in
    order by the checker), or None for an empty body.
    """
    header_code = _header_code_from_includes(includes)
    if type(code) == "list":
        return [_AC_LANG_PROGRAM_TEMPLATE.format(header_code, body) for body in code]
    return _AC_LANG_PROGRAM_TEMPLATE.format(header_code, code if code else "")

# AC_CHECK_FUNC default code template.
#
# Source of truth (compare against this when upstream changes):
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/c.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/c.m4
#   Macro: AC_LANG_FUNC_LINK_TRY(C)
#
# C comments are intentionally stripped — they bake into every check
# spec JSON and every compile invocation. Each remaining line is
# load-bearing:
#
#   - innocuous-define / <limits.h> / #undef dance neutralizes any
#     conflicting prototype <limits.h> drags in (HP-UX 11i's gettimeofday
#     is the canonical case) so our `char FUNC (void);` isn't shadowed.
#   - `char FUNC (void);` prototype — verbatim from upstream autoconf
#     2.72 `AC_LANG_FUNC_LINK_TRY(C)`, which likewise uses the explicit
#     `(void)` form (NOT K&R empty parens).  Explicit `(void)` keeps
#     the probe compiling on modern clang, which escalates
#     `-Wstrict-prototypes` / `-Wimplicit-function-declaration` to
#     errors by default — a K&R probe would silently fail and report
#     the function ABSENT.
#   - `__stub_FUNC` / `__stub___FUNC` guard catches glibc functions that
#     always return ENOSYS. Without it we'd report HAVE_FUNC=1 and
#     consumers would call the stub at runtime.
#
# MSVC deviation: upstream autoconf has no MSVC story. The `_MSC_VER`
# branch returns `int` (no GCC builtins to confuse).  Nothing else is
# added: UCRT defines printf, snprintf, vsnprintf, swprintf and friends
# inline in its headers, so this probe reports them absent exactly as
# GNU autoconf does on MSVC.  gnulib relies on that outcome (probe no,
# AC_CHECK_DECL yes) to name its replacements rpl_* instead of clashing
# with the inline definitions; see gl_REPLACE_SNPRINTF in snprintf.m4.
# Everyone else wants to know whether the function is callable, which
# is what _AC_CHECK_FUNC_MSVC_INLINE_TEMPLATE below answers.
_AC_CHECK_FUNC_DEFAULT_TEMPLATE = """\
#define {function} innocuous_{function}
#include <limits.h>
#undef {function}
#ifdef __cplusplus
extern "C"
#endif
#if defined _MSC_VER
int {function} (void);
#else
char {function} (void);
#endif
#if defined __stub_{function} || defined __stub___{function}
choke me
#endif
int main(void) {{ return {function}(); }}
"""

# Second program of AC_CHECK_FUNC's default `code` list.  The checker
# tries a `code` list in order until one program succeeds, so this runs
# only after the template above failed to link, which on MSVC it does for
# the UCRT's header-inline printf and scanf families (see "MSVC deviation"
# above).  That "no" is GNU's literal answer and the one gnulib's
# replacement logic is built on, but it is the wrong answer for a consumer
# that gates a plain call on HAVE_<FUNCTION>.  References:
#   https://learn.microsoft.com/en-us/cpp/porting/visual-cpp-change-history-2003-2015#stdioh-and-conioh
#   https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/doc/posix-functions/snprintf.texi#L15-L16
#   https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/snprintf.m4#L45-L62
#
# This probe includes the default headers (AC_INCLUDES_DEFAULT) and
# takes the function's address.  Taking the address forces an
# out-of-line copy of an inline function into the conftest object, so the
# link succeeds with no extra library.  The address is stored through a
# volatile pointer so the optimiser cannot fold the comparison away and
# drop the symbol reference.  It never turns a "yes" into a "no", and it
# only turns a "no" into a "yes" when the function is genuinely callable:
# a function-like macro has no address (compile error), and a function
# that is declared but defined in no default library still fails to link.
#
# The `_MSC_VER` guard (cl.exe and clang-cl define it; MinGW does not)
# keeps it a Microsoft-CRT probe: elsewhere it fails at preprocessing, so
# every non-MSVC result is exactly GNU's.  On GNU compilers that costs one
# fast-failing extra compile per function the bare-symbol probe rejected.
# A check that wants GNU's literal answer on MSVC passes GNU's program
# alone, `code = utils.AC_LANG_FUNC_LINK_TRY(function)`, as the gnulib
# ports do.
_AC_CHECK_FUNC_MSVC_INLINE_TEMPLATE = """\
#if !defined _MSC_VER
#error "header-inline function probe: Microsoft CRT only"
#endif
{includes}
static void (*volatile rules_cc_autoconf_func_addr)(void);
int main(void) {{
    rules_cc_autoconf_func_addr = (void (*)(void)) &{function};
    return 0;
}}
"""

# Upstream AC_LANG_CALL(C++) uses this shape for every function
# (https://github.com/autotools-mirror/autoconf/blob/v2.73/lib/autoconf/c.m4#L251-L266)
# — no main-branch, unlike AC_LANG_CALL(C).
_AC_LANG_CALL_CPP_TEMPLATE = """\
namespace conftest {{
extern "C" int {function}();
}}
int main(void) {{ return conftest::{function}(); }}
"""

def _ac_lang_func_link_try(function):
    """Return GNU autoconf's `AC_LANG_FUNC_LINK_TRY(C)` program for `function`.

    The first program of `AC_CHECK_FUNC`'s default `code` list. Pass it alone
    as `code` to get GNU's literal answer on every compiler; see
    `AC_CHECK_FUNC` for when that matters.

    Args:
        function: Name of the function (e.g., `"snprintf"`)

    Returns:
        C source for the link probe.
    """
    return _AC_CHECK_FUNC_DEFAULT_TEMPLATE.format(function = function)

def _library_function_link_test_code(function, language):
    """Return source for AC_CHECK_LIB/AC_SEARCH_LIBS function-link probes."""
    if language in ["cpp", "c++"]:
        return _AC_LANG_CALL_CPP_TEMPLATE.format(function = function)

    # C main-branch: AC_LANG_PROGRAM already defines main, so no external
    # decl (https://github.com/autotools-mirror/autoconf/blob/v2.73/lib/autoconf/c.m4#L127-L139).
    if function == "main":
        return "int main(void) { return main(); }\n"

    # TODO: replace with upstream AC_LANG_CALL(C) shape (PR #175 follow-up).
    return _AC_CHECK_FUNC_DEFAULT_TEMPLATE.format(function = function)

# AC_CHECK_TYPE probe template.
#
# Source of truth:
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/types.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/types.m4
#   Macro: _AC_CHECK_TYPE_NEW_BODY
#
# Upstream does TWO compiles — both are required to faithfully
# distinguish a real type from a variable:
#
#   1. `sizeof({type_name})` must COMPILE — succeeds for types and for
#      variables (sizeof works on both).
#   2. `sizeof(({type_name}))` must FAIL TO COMPILE — only types fail,
#      because `({type_name})` is a cast operator without an operand.
#      For a variable, the parenthesized form is a valid expression and
#      sizeof accepts it.
#
# Type is confirmed iff (probe 1 succeeds AND probe 2 fails). Without
# the second probe we'd false-positive when callers pass a variable
# name to AC_CHECK_TYPE.
#
# `{expr}` is the substitution slot — the runner emits the primary
# probe with `expr=TYPE` and the must-fail probe with `expr=(TYPE)`.
_AC_CHECK_TYPE_TEMPLATE = """\
{header_code}
int main(void) {{
    if (sizeof({expr}))
        return 0;
    return 1;
}}
"""

def _add_conditionals(
        check,
        if_true = None,
        if_false = None):
    """Add conditional values to a check dictionary.

    Args:
        check: The check dictionary to add conditionals to.
        if_true: Value to use when check succeeds (string or None).
        if_false: Value to use when check fails (string or None).

    Returns:
        The modified check dictionary.
    """
    if if_true != None:
        check["if_true"] = if_true
    if if_false != None:
        check["if_false"] = if_false
    return check

def _normalize_for_cache_name(s):
    """Normalize a string for use in cache variable names.

    Replaces special characters with underscores, following autoconf conventions.
    """
    return s.replace("/", "_").replace(".", "_").replace("-", "_").replace(" ", "_").replace("*", "P").upper()

def _get_cache_name_for_header(header):
    """Get autoconf cache variable name for AC_CHECK_HEADER.

    Args:
        header: Header name (e.g., "stdio.h", "sys/stat.h")

    Returns:
        Cache variable name (e.g., "ac_cv_header_stdio_h", "ac_cv_header_sys_stat_h")
    """
    normalized = _normalize_for_cache_name(header)
    return "ac_cv_header_" + normalized.lower()

def _get_cache_name_for_func(function):
    """Get autoconf cache variable name for AC_CHECK_FUNC.

    Args:
        function: Function name (e.g., "printf", "malloc")

    Returns:
        Cache variable name (e.g., "ac_cv_func_printf", "ac_cv_func_malloc")
    """
    normalized = _normalize_for_cache_name(function)
    return "ac_cv_func_" + normalized.lower()

def _get_cache_name_for_decl(symbol):
    """Get autoconf cache variable name for AC_CHECK_DECL.

    Args:
        symbol: Symbol name (e.g., "NULL", "stdout")

    Returns:
        Cache variable name (e.g., "ac_cv_have_decl_NULL", "ac_cv_have_decl_stdout")
    """
    normalized = _normalize_for_cache_name(symbol)
    return "ac_cv_have_decl_" + normalized.lower()

def _get_cache_name_for_type(type_name):
    """Get autoconf cache variable name for AC_CHECK_TYPE.

    Args:
        type_name: Type name (e.g., "size_t", "pthread_t")

    Returns:
        Cache variable name (e.g., "ac_cv_type_size_t", "ac_cv_type_pthread_t")
    """
    normalized = _normalize_for_cache_name(type_name)
    return "ac_cv_type_" + normalized.lower()

def _get_cache_name_for_sizeof(type_name):
    """Get autoconf cache variable name for AC_CHECK_SIZEOF.

    Args:
        type_name: Type name (e.g., "int", "long")

    Returns:
        Cache variable name (e.g., "ac_cv_sizeof_int", "ac_cv_sizeof_long")
    """
    normalized = _normalize_for_cache_name(type_name)
    return "ac_cv_sizeof_" + normalized.lower()

def _validate_not_select(value, param_name, macro_name):
    """Validate that a value is not a select().

    Bazel's select() cannot be used with AC_DEFINE, AC_SUBST, or M4_VARIABLE
    because these macros are evaluated at loading time to produce JSON,
    but select() is only resolved at analysis time.

    For platform-specific values, use the `condition` parameter with
    platform detection checks instead.

    Args:
        value: The value to check.
        param_name: Name of the parameter for error message.
        macro_name: Name of the macro for error message.
    """
    if type(value) == "select":
        fail((
            "{}() does not support select() for the '{}' parameter. " +
            "select() is resolved at analysis time, but macro checks are " +
            "evaluated at loading time. For platform-specific values, use " +
            "the 'condition' parameter with a platform detection check, or " +
            "create separate targets for different platforms."
        ).format(macro_name, param_name))

def _ac_check_header(
        header,
        name = None,
        define = None,
        includes = None,
        language = "c",
        compile_defines = None,
        copts = None,
        requires = None,
        subst = None):
    """Check for a header file.

    Original m4 example:
    ```m4
    AC_CHECK_HEADER([stdio.h])
    AC_CHECK_HEADER([pthread.h], [AC_CHECK_FUNC([pthread_create])])
    ```

    Example:
    ```python
    # Cache variable only (no define, no subst)
    macros.AC_CHECK_HEADER("stdio.h")
    # -> Creates cache variable: "ac_cv_header_stdio_h"

    # Cache variable + define (explicit name)
    macros.AC_CHECK_HEADER("pthread.h", define = "HAVE_PTHREAD_H")
    # -> Creates cache variable: "ac_cv_header_pthread_h"
    # -> Creates define: "HAVE_PTHREAD_H" in config.h

    # Cache variable + define (using cache var name)
    macros.AC_CHECK_HEADER("pthread.h", define = True)
    # -> Creates cache variable: "ac_cv_header_pthread_h"
    # -> Creates define: "ac_cv_header_pthread_h" in config.h
    ```

    Args:
        header: Name of the header file (e.g., `"stdio.h"`)
        name: Cache variable name (defaults to `ac_cv_header_<HEADER>` following autoconf convention)
        define: Define behavior:
            - `None` (default): No define is created, only cache variable
            - `True`: Create define using the cache variable name (`name`)
            - `"HAVE_FOO"`: Create define with explicit name `HAVE_FOO` (implies `define=True`)
        includes: Optional list of headers to include.
        language: Language to use for check (`"c"` or `"cpp"`)
        compile_defines: Optional list of preprocessor define names from previous checks
            to add before includes (e.g., `["_GNU_SOURCE", "_DARWIN_C_SOURCE"]`).
            Each string must match the define name of a previous check. The values
            from those checks will be used automatically.
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11", "-D_POSIX_C_SOURCE=200809L"]`). Appended after
            the autoconf toolchain's own copts so they take precedence on
            last-wins conflicts.
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        subst: Subst behavior:
            - `None` (default): No subst is created, only cache variable
            - `True`: Create subst using the cache variable name (`name`)
            - `"HAVE_FOO"`: Create subst with explicit name `HAVE_FOO` (implies `subst=True`)

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    # Generate cache variable name if not provided
    if not name:
        name = _get_cache_name_for_header(header)

    # Generate code to include the header
    header_code = _AC_INCLUDE_FORMAT_WITH_NEWLINE.format(header)
    if includes:
        header_code = _header_code_from_includes(includes) + "\n" + header_code

    check = {
        "code": header_code,
        "language": language,
        "name": name,  # Cache variable name (e.g., "ac_cv_header_stdio_h")
        "type": "compile",  # Header checks are just compile checks with #include code
    }

    if define:
        check["define"] = define
    if subst:
        check["subst"] = subst
    if compile_defines:
        check["compile_defines"] = compile_defines
    if copts:
        check["copts"] = copts
    if requires:
        check["requires"] = requires

    return make_check(check)

def _ac_check_func(
        function,
        name = None,
        *,
        define = None,
        code = None,
        language = "c",
        compile_defines = None,
        copts = None,
        linkopts = None,
        requires = None,
        subst = None):
    """Check for a function.

    Original m4 example:
    ```m4
    AC_CHECK_FUNC([malloc])
    AC_CHECK_FUNC([mmap], [AC_DEFINE([HAVE_MMAP_FEATURE], [1])])
    ```

    The default `code` is a list of two programs, tried in order. The first
    is GNU autoconf's (`utils.AC_LANG_FUNC_LINK_TRY`): declare the function
    with a dummy prototype, call it, and link against the default
    libraries. The second runs only if that fails and only under
    `_MSC_VER`: it includes `AC_INCLUDES_DEFAULT` and takes the function's
    address, because the UCRT implements the printf and scanf families as
    header-inline functions with no linker symbol. GNU autoconf itself
    reports those absent on MSVC; this check reports them present, which
    is what a `HAVE_<FUNCTION>` consumer needs. Results on every other
    compiler are exactly GNU's. Passing `code` replaces the list: a check
    that wants GNU's literal answer on MSVC passes
    `code = utils.AC_LANG_FUNC_LINK_TRY(function)` alone. gnulib ports
    verified against GNU autoconf do so for the printf family, because
    gnulib documents that answer as MSVC 14's state and builds its
    replacement logic on it:

    - https://learn.microsoft.com/en-us/cpp/porting/visual-cpp-change-history-2003-2015#stdioh-and-conioh
    - https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/doc/posix-functions/snprintf.texi#L15-L16
    - https://github.com/coreutils/gnulib/blob/1039a5f2cee3cda1c11f64a5eb3a15b2e87cd2f0/m4/snprintf.m4#L45-L62

    Example:
    ```python
    # Cache variable only (no define, no subst)
    macros.AC_CHECK_FUNC("malloc")
    # -> Creates cache variable: "ac_cv_func_malloc"

    # Cache variable + define (explicit name)
    macros.AC_CHECK_FUNC("mmap", define = "HAVE_MMAP")
    # -> Creates cache variable: "ac_cv_func_mmap"
    # -> Creates define: "HAVE_MMAP" in config.h

    # Cache variable + define (using cache var name)
    macros.AC_CHECK_FUNC("mmap", define = True)
    # -> Creates cache variable: "ac_cv_func_mmap"
    # -> Creates define: "ac_cv_func_mmap" in config.h

    # Cache variable + subst
    macros.AC_CHECK_FUNC("_Exit", subst = True)
    # -> Creates cache variable: "ac_cv_func__Exit"
    # -> Creates subst: "ac_cv_func__Exit" in subst.h
    ```

    Args:
        function: Name of the function (e.g., `"printf"`)
        name: Cache variable name (defaults to `ac_cv_func_<FUNCTION>` following autoconf convention)
        define: Define behavior:
            - `None` (default): No define is created, only cache variable
            - `True`: Create define using the cache variable name (`name`)
            - `"HAVE_FOO"`: Create define with explicit name `HAVE_FOO` (implies `define=True`)
        code: Custom program to compile and link, or a list of programs tried
            in order until one links (optional). Replaces the default list
            described above.
        language: Language to use for check (`"c"` or `"cpp"`)
        compile_defines: Optional list of preprocessor define names from previous checks
            to add before includes (e.g., `["_GNU_SOURCE", "_DARWIN_C_SOURCE"]`).
            Each string must match the define name of a previous check. The values
            from those checks will be used automatically.
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Appended after the autoconf toolchain's
            own copts so they take precedence on last-wins conflicts.
        linkopts: Optional list of extra linker flags for this check
            (e.g., `["-pthread"]`). Appended after the toolchain's link
            flags.
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        subst: Subst behavior:
            - `None` (default): No subst is created, only cache variable
            - `True`: Create subst using the cache variable name (`name`)
            - `"HAVE_FOO"`: Create subst with explicit name `HAVE_FOO` (implies `subst=True`)

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    # Generate cache variable name if not provided
    if not name:
        name = _get_cache_name_for_func(function)

    check = {
        "language": language,
        "name": name,  # Cache variable name
        "type": "function",
    }

    if code:
        # Caller-supplied program(s) replace the default list.
        check["code"] = code
    else:
        check["code"] = [
            _ac_lang_func_link_try(function),
            _AC_CHECK_FUNC_MSVC_INLINE_TEMPLATE.format(
                includes = _AC_INCLUDES_DEFAULT,
                function = function,
            ),
        ]
    if compile_defines:
        check["compile_defines"] = compile_defines
    if copts:
        check["copts"] = copts
    if linkopts:
        check["linkopts"] = linkopts
    if requires:
        check["requires"] = requires

    if define:
        check["define"] = define
    if subst:
        check["subst"] = subst

    return make_check(check)

def _ac_check_type(
        type_name,
        *,
        name = None,
        define = None,
        includes = None,
        language = "c",
        compile_defines = None,
        copts = None,
        requires = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Check for a type.

    Original m4 example:
    ```m4
    AC_CHECK_TYPE([size_t])
    AC_CHECK_TYPE([pthread_t], [], [], [[#include <pthread.h>]])
    ```

    Example:
    ```python
    # Cache variable only (no define, no subst)
    macros.AC_CHECK_TYPE("size_t")
    # -> Creates cache variable: "ac_cv_type_size_t"

    # Cache variable + define (explicit name)
    macros.AC_CHECK_TYPE("pthread_t", includes = ["#include <pthread.h>"], define = "HAVE_PTHREAD_T")
    # -> Creates cache variable: "ac_cv_type_pthread_t"
    # -> Creates define: "HAVE_PTHREAD_T" in config.h
    ```

    Args:
        type_name: Name of the type (e.g., `size_t`)
        name: Cache variable name (defaults to `ac_cv_type_<TYPE>` following autoconf convention)
        define: Define behavior:
            - `None` (default): No define is created, only cache variable
            - `True`: Create define using the cache variable name (`name`)
            - `"HAVE_FOO"`: Create define with explicit name `HAVE_FOO` (implies `define=True`)
        includes: Optional list of headers to include (e.g. `["#include <pthread.h>"]`).
            If not specified, uses AC_INCLUDES_DEFAULT.
        language: Language to use for check (`"c"` or `"cpp"`)
        compile_defines: Optional list of preprocessor define names from previous checks
            to add before includes (e.g., `["_GNU_SOURCE", "_DARWIN_C_SOURCE"]`).
            Each string must match the define name of a previous check. The values
            from those checks will be used automatically.
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Appended after the autoconf toolchain's
            own copts so they take precedence on last-wins conflicts.
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        if_true: Value to use when check succeeds (currently not used for this check type).
        if_false: Value to use when check fails (currently not used for this check type).
        subst: Subst behavior:
            - `None` (default): No subst is created, only cache variable
            - `True`: Create subst using the cache variable name (`name`)
            - `"HAVE_FOO"`: Create subst with explicit name `HAVE_FOO` (implies `subst=True`)

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    # Generate cache variable name if not provided
    if not name:
        name = _get_cache_name_for_type(type_name)

    # Handle define parameter
    define_name = None
    if define:
        if define == True:
            define_name = name
        else:
            define_name = define

    # Handle subst parameter
    subst_name = None
    if subst:
        if subst == True:
            subst_name = name
        else:
            subst_name = subst

    check = {
        # Always set define field (required by Check class)
        # Use define_name if provided, otherwise use cache variable name
        "define": define_name if define_name else name,
        "language": language,
        "name": name,  # Cache variable name
        "type": "type",
    }

    # Two probes per the upstream _AC_CHECK_TYPE_NEW_BODY contract — see
    # _AC_CHECK_TYPE_TEMPLATE for full rationale. The primary probe uses
    # `sizeof(TYPE)` (must compile); `code_must_fail` uses `sizeof((TYPE))`
    # (must NOT compile — only types fail it, variables don't). The runner
    # confirms the type iff primary succeeds AND code_must_fail fails.
    header_code = (_header_code_from_includes(includes) if includes else _AC_INCLUDES_DEFAULT)
    check["code"] = _AC_CHECK_TYPE_TEMPLATE.format(
        header_code = header_code,
        expr = type_name,
    )
    check["code_must_fail"] = _AC_CHECK_TYPE_TEMPLATE.format(
        header_code = header_code,
        expr = "(" + type_name + ")",
    )

    if compile_defines:
        check["compile_defines"] = compile_defines
    if copts:
        check["copts"] = copts
    if requires:
        check["requires"] = requires

    if subst_name:
        check["subst"] = subst_name

    _add_conditionals(check, if_true, if_false)
    return make_check(check)

def _ac_try_compile(
        *,
        code = None,
        name = None,
        define = None,
        includes = None,
        language = "c",
        compile_defines = None,
        copts = None,
        requires = None,
        if_true = None,
        if_false = None,
        subst = None,
        error = None):
    """Try to compile custom code.

    Original m4 example:
    ```m4
    AC_TRY_COMPILE([#include <stdio.h>], [printf("test");], [AC_DEFINE([HAVE_PRINTF], [1])])
    ```

    Example:
    ```python
    load("//autoconf:checks.bzl", "utils")
    macros.AC_TRY_COMPILE(
        code = "#include <stdio.h>\\nint main() { printf(\\"test\\"); return 0; }",
        define = "HAVE_PRINTF",
    )
    macros.AC_TRY_COMPILE(file = ":test.c", define = "CUSTOM_CHECK")
    macros.AC_TRY_COMPILE(
        includes = ["pthread.h"],
        code = "int x = PTHREAD_CREATE_DETACHED; (void)x;",
        define = "HAVE_PTHREAD_CREATE_DETACHED",
    )
    macros.AC_TRY_COMPILE(
        code = utils.AC_LANG_PROGRAM(["#include <stdio.h>"], "printf(\"test\");"),
        define = "HAVE_PRINTF",
    )
    ```

    Note:
        This is a rules_cc_autoconf extension. While GNU Autoconf has an
        obsolete AC_TRY_COMPILE macro (replaced by AC_COMPILE_IFELSE), this
        version adds support for file-based checks which is useful in Bazel.

        When `includes` is provided along with `code`, the code is treated as
        the body of main() and the includes are prepended. For the AC_LANG_PROGRAM
        pattern (prologue + body), use `utils.AC_LANG_PROGRAM(prologue, body)` and
        pass the result as `code`.

    Args:
        code: Code to compile. If `includes` is also provided, this is treated as
            the body of main(). Otherwise, it should be complete C code. For
            AC_LANG_PROGRAM-style tests, use code = utils.AC_LANG_PROGRAM(prologue, body).
            May be a list of programs (or bodies, with `includes`): they are
            tried in order and the check succeeds when one compiles.
        name: Cache variable name.
        define: Define name to set if compilation succeeds
        includes: Optional list of headers to include. When provided, `code` is
            treated as the body of main() function.
        language: Language to use for check (`"c"` or `"cpp"`)
        compile_defines: Optional list of preprocessor define names from previous checks
            to add before includes (e.g., `["_GNU_SOURCE", "_DARWIN_C_SOURCE"]`).
            Each string must match the define name of a previous check. The values
            from those checks will be used automatically.
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-msse2", "-std=c11"]`).
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        if_true: Value to use when check succeeds (currently not used for this check type).
        if_false: Value to use when check fails (currently not used for this check type).
        subst: If True, automatically create a substitution variable with the same name
            that will be set to "1" if the check succeeds, "0" if it fails.
        error: Stop the build with this message when the check fails: `AC_MSG_ERROR` in the
            branch configure runs when the test does not pass, e.g. a mandatory language standard.

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    if not code and not includes:
        fail("AC_TRY_COMPILE: Either 'code' or 'includes' with 'code' must be provided. For AC_LANG_PROGRAM pattern use code = utils.AC_LANG_PROGRAM(prologue, body).")
    if not name and not define:
        fail("AC_TRY_COMPILE requires `name` or `define`.")

    if name == None:
        name = "ac_cv_try_compile_{}".format(define)

    check = {
        "language": language,
        "name": name,
        "type": "compile",
    }

    if define == True:
        define = name

    if define:
        check["define"] = define

    if includes:
        # When includes is provided, code is the body of main()
        check["code"] = _wrap_bodies_with_includes(includes, code)
    elif code:
        check["code"] = code

    if compile_defines:
        check["compile_defines"] = compile_defines
    if copts:
        check["copts"] = copts
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst
    if error != None:
        check["error"] = error

    _add_conditionals(check, if_true, if_false)
    return make_check(check)

# The value of __STDC_VERSION__ (C) or __cplusplus / _MSVC_LANG (C++) a
# compiler reports for each standard.  C89 has no __STDC_VERSION__ at all;
# the GNU dialects report the same value as the ISO standard they extend.
# buildifier: disable=unsorted-dict-items
_C_STANDARD_VERSIONS = {
    "c89": 0,
    "c90": 0,
    "c94": 199409,
    "c99": 199901,
    "c11": 201112,
    "c17": 201710,
    "c18": 201710,
    "c23": 202311,
}

# buildifier: disable=unsorted-dict-items
_CXX_STANDARD_VERSIONS = {
    "c++98": 199711,
    "c++03": 199711,
    "c++11": 201103,
    "c++14": 201402,
    "c++17": 201703,
    "c++20": 202002,
    "c++23": 202302,
    # Not final: what GCC and clang report for -std=c++26 today.
    "c++26": 202400,
}

# The MSVC switch that reaches each standard (its C default is C89, its C++
# default C++14); the GNU spelling is always -std=<standard>.
_MSVC_C_SWITCHES = {"c11": "/std:c11", "c17": "/std:c17", "c18": "/std:c17", "c23": "/std:clatest", "c99": "/std:c11"}
_MSVC_CXX_SWITCHES = {"c++17": "/std:c++17", "c++20": "/std:c++20", "c++23": "/std:c++latest", "c++26": "/std:c++latest"}

# Per comparison: the cache-name suffix and how the requirement reads, with
# {std} the standard and {lang} "C" or "C++".
_STANDARD_COMPARISONS = {
    "<": ("_older", "a {lang} compiler in a mode earlier than {std}"),
    "<=": ("_at_most", "a {lang} compiler in {std} mode or earlier"),
    "==": ("_exact", "a {lang} compiler in exactly {std} mode"),
    ">": ("_newer", "a {lang} compiler in a mode later than {std}"),
    ">=": ("", "a {std} or later {lang} compiler"),
}

def _ac_lang_standard(
        standard,
        *,
        name = None,
        compare = ">=",
        define = None,
        error = None,
        copts = None,
        requires = None):
    """Check the language standard the compiler is running in.

    The probe compares `__STDC_VERSION__` (C) or `__cplusplus` -- `_MSVC_LANG`
    on MSVC, whose `__cplusplus` stays at 199711L -- with the value of
    `standard`, under the flags every check sees: the toolchain's, `--copt` /
    `--conlyopt` / `--cxxopt`, and the target's own `copts` / `conlyopts` /
    `cxxopts`.  It is
    the test behind `AC_PROG_CC_C99`, `AC_PROG_CC_STDC` and
    `AX_CXX_COMPILE_STDCXX`'s mandatory mode, as one check: configure
    switches the compiler into the mode it needs and stops when it cannot;
    a Bazel build takes its standard from the root module, so the check
    reports, or stops the build, instead.

    Original m4 example:
    ```m4
    AC_PROG_CC_C99
    AX_CXX_COMPILE_STDCXX([17], [noext], [mandatory])
    ```

    Example:
    ```python
    # Stop the build unless the C compiler is in C11 mode or later.
    checks.AC_LANG_STANDARD("c11", error = True)
    # Record whether the C++ compiler is in C++17 mode or later.
    checks.AC_LANG_STANDARD("c++17", define = "HAVE_CXX17")
    # Exactly C99 (the GNU dialect reports the same value).
    checks.AC_LANG_STANDARD("c99", compare = "==", error = "C99 required")
    ```

    Note:
        This is a rules_cc_autoconf extension.  Dialects compare equal to
        the standard they extend (`gnu11` is `c11`), and the standard is the
        build's: a `-std` of the target's own `conlyopts` / `cxxopts` is seen,
        a dependency's is not.

    Args:
        standard: `c89` .. `c23` or `c++98` .. `c++26`, with or without a `gnu` prefix.
        name: Cache variable name. Defaults to `ac_cv_std_<standard>` plus a suffix
            for comparisons other than `>=` (`ac_cv_std_c99_exact`).
        compare: How the compiler's standard must relate to `standard`: `>=` (default),
            `==`, `<=`, `>` or `<`.
        define: Define name to set when the comparison holds.
        error: Stop the build when the comparison does not hold: `True` for a message
            naming the flags to add (GNU and MSVC spellings), or a message of your own.
        copts: Optional list of extra compiler flags for this check.
        requires: Requirements that must be met for this check to run.

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    lowered = standard.lower()
    base = lowered.replace("gnu++", "c++") if lowered.startswith("gnu++") else (
        "c" + lowered[3:] if lowered.startswith("gnu") else lowered
    )
    cxx = "++" in base
    versions = _CXX_STANDARD_VERSIONS if cxx else _C_STANDARD_VERSIONS
    if base not in versions:
        fail("AC_LANG_STANDARD: unknown standard {}; one of {}".format(
            standard,
            sorted(_C_STANDARD_VERSIONS.keys()) + sorted(_CXX_STANDARD_VERSIONS.keys()),
        ))
    if compare not in _STANDARD_COMPARISONS:
        fail("AC_LANG_STANDARD: compare must be one of {}".format(sorted(_STANDARD_COMPARISONS.keys())))
    suffix, wording = _STANDARD_COMPARISONS[compare]

    if cxx:
        prologue = "#if defined _MSVC_LANG\n# define RCCA_STD_VERSION _MSVC_LANG\n#else\n# define RCCA_STD_VERSION __cplusplus\n#endif\n"
    else:
        prologue = "#if defined __STDC_VERSION__\n# define RCCA_STD_VERSION __STDC_VERSION__\n#else\n# define RCCA_STD_VERSION 0\n#endif\n"
    code = prologue + "#if !(RCCA_STD_VERSION {} {}L)\n#error \"not {}\"\n#endif\nint main(void) {{ return 0; }}\n".format(
        compare,
        versions[base],
        wording.format(std = base.upper(), lang = "C++" if cxx else "C"),
    )

    if error == True:
        error = wording.format(std = base.upper(), lang = "C++" if cxx else "C") + " is required"

        # The flag to add is only knowable for "at least" and "exactly"; and
        # MSVC's switch only names the standard exactly where it has one for
        # it (C99 is reached through /std:c11, C++23 through /std:c++latest).
        if compare in (">=", "=="):
            flag = "--cxxopt=" if cxx else "--copt="
            spellings = flag + "-std=" + lowered + " (GCC, clang)"
            msvc = (_MSVC_CXX_SWITCHES if cxx else _MSVC_C_SWITCHES).get(base)
            exact = msvc != None and not msvc.endswith("latest") and base != "c99"
            if msvc and (compare == ">=" or exact):
                spellings += " or " + flag + msvc + " (MSVC)"
            error += "; build with " + spellings

    if name == None:
        name = "ac_cv_std_" + base.replace("++", "xx") + suffix

    return _ac_try_compile(
        code = code,
        name = name,
        define = define,
        language = "cpp" if cxx else "c",
        copts = copts,
        requires = requires,
        error = error if error else None,
    )

def _ax_cxx_compile_stdcxx(version, ext = "ext", mandatory = True):
    """AX_CXX_COMPILE_STDCXX from the autoconf archive: is the C++ compiler in C++<version> mode?

    Defines `HAVE_CXX<version>` when it is (or a later one), and in mandatory
    mode stops the build when it is not.  The macro itself would add
    `-std=c++<version>` or `-std=gnu++<version>` to CXX; a Bazel build's
    standard comes from the root module (`--cxxopt`) or the toolchain, so
    only the test remains.

    Original m4 example:
    ```m4
    AX_CXX_COMPILE_STDCXX([17], [noext], [mandatory])
    ```

    Example:
    ```python
    checks.AX_CXX_COMPILE_STDCXX("17", "noext", mandatory = True)
    ```

    Args:
        version: `11`, `14`, `17`, `20`, `23` or `26`.
        ext: `ext` or `noext`, as in the macro.  Accepted for fidelity; both dialects
            report the same `__cplusplus`, so it does not change the test.
        mandatory: Stop the build when the compiler is not in that mode (the macro's
            `mandatory`); `False` is its `optional`.

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    if ext not in ("ext", "noext"):
        fail("AX_CXX_COMPILE_STDCXX: ext must be `ext` or `noext`, got {}".format(ext))
    version = str(version)
    return _ac_lang_standard(
        "c++" + version,
        name = "ax_cv_cxx_compile_cxx" + version,
        define = "HAVE_CXX" + version,
        error = True if mandatory else None,
    )

def _ac_try_link(
        *,
        code = None,
        name = None,
        define = None,
        includes = None,
        language = "c",
        compile_defines = None,
        copts = None,
        linkopts = None,
        requires = None,
        if_true = 1,
        if_false = 0,
        subst = None,
        error = None):
    """Try to compile and link custom code.

    This function mirrors GNU Autoconf's `AC_LINK_IFELSE` macro, which uses
    `AC_LANG_PROGRAM` to construct test programs. In Bazel, use `code` (optionally
    with `includes`). For the AC_LANG_PROGRAM pattern, pass
    code = utils.AC_LANG_PROGRAM(prologue, body).

    Comparison with GNU Autoconf:

    **GNU Autoconf:**
    ```m4
    AC_LINK_IFELSE(
        [AC_LANG_PROGRAM(
            [[#include <stdio.h>]],     # Prologue (includes/declarations)
            [[printf("test");]]         # Body (code inside main())
        )],
        [AC_DEFINE([HAVE_PRINTF], [1])],
        []
    )
    ```

    **Bazel (AC_LANG_PROGRAM pattern):**
    ```python
    load("//autoconf:checks.bzl", "utils")
    checks.AC_TRY_LINK(
        code = utils.AC_LANG_PROGRAM(["#include <stdio.h>"], "printf(\"test\");"),
        define = "HAVE_PRINTF",
    )
    ```

    **Bazel (includes pattern - backward compat):**
    ```python
    checks.AC_TRY_LINK(
        includes = ["stdio.h"],
        code = "printf(\"test\");",     # Treated as body of main()
        define = "HAVE_PRINTF",
    )
    ```

    **Bazel (raw code pattern):**
    ```python
    checks.AC_TRY_LINK(
        code = "#include <stdio.h>\\nint main() { printf(\\"test\\"); return 0; }",
        define = "HAVE_PRINTF",
    )
    ```

    Note:
        This is similar to AC_TRY_COMPILE but also links the code, which is necessary
        to verify that functions are available at link time (not just declared).

    Args:
        code: Code to compile and link. If `includes` is also provided, this is
            treated as the body of main(). Otherwise, it should be complete C code.
            For AC_LANG_PROGRAM-style tests use code = utils.AC_LANG_PROGRAM(prologue, body).
            May be a list of programs (or bodies, with `includes`): they are
            tried in order and the check succeeds when one links.
        name: Cache variable name.
        define: Define name to set if compilation and linking succeeds
        includes: Optional list of headers to include (backward compatibility).
            When provided, `code` is treated as the body of main() function.
        language: Language to use for check (`"c"` or `"cpp"`)
        compile_defines: Optional list of preprocessor define names from previous checks
            to add before includes (e.g., `["_GNU_SOURCE", "_DARWIN_C_SOURCE"]`).
            Each string must match the define name of a previous check. The values
            from those checks will be used automatically.
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-msse2", "-std=c11"]`).
        linkopts: Optional list of extra linker flags for this check
            (e.g., `["-lpthread", "-Wl,--as-needed"]`).
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        if_true: Value to use when check succeeds (currently not used for this check type).
        if_false: Value to use when check fails (currently not used for this check type).
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).
        error: Stop the build with this message when the check fails: `AC_MSG_ERROR` in the
            branch configure runs when the test does not pass, e.g. a mandatory language standard.

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    if not code and not includes:
        fail("AC_TRY_LINK: Either 'code' or 'includes' with 'code' must be provided. For AC_LANG_PROGRAM pattern use code = utils.AC_LANG_PROGRAM(prologue, body).")
    if not name and not define:
        fail("AC_TRY_LINK requires `name` or `define`.")

    if name == None:
        name = "ac_cv_try_link_{}".format(define)

    check = {
        "language": language,
        "name": name,
        "type": "link",
    }

    if define == True:
        define = name

    if define:
        check["define"] = define

    if includes:
        # Backward compatibility: includes + code pattern
        check["code"] = _wrap_bodies_with_includes(includes, code)
    elif code:
        check["code"] = code

    if compile_defines:
        check["compile_defines"] = compile_defines
    if copts:
        check["copts"] = copts
    if linkopts:
        check["linkopts"] = linkopts
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst
    if error != None:
        check["error"] = error

    _add_conditionals(check, if_true, if_false)
    return make_check(check)

# Equivalent to AC_LANG_PROGRAM(C) with empty prologue and empty body.
# Used for compiler/linker availability probes where the test is just
# "does the toolchain produce a runnable artifact?".
_AC_SIMPLE_MAIN_TEMPLATE = """\
int main(void) { return 0; }
"""

def _ac_prog_cc(requires = None):
    """Check that a C compiler is available.

    Original m4 example:
    ```m4
    AC_PROG_CC
    AC_PROG_CC([gcc clang])
    ```

    Example:
    ```python
    macros.AC_PROG_CC()
    ```

    Note:
        This is mostly a no-op in Bazel since the toolchain must be configured,
        but returns a check that will verify the compiler works.

    Args:
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    return _ac_try_compile(
        code = _AC_SIMPLE_MAIN_TEMPLATE,
        define = "HAVE_C_COMPILER",
        language = "c",
        requires = requires,
    )

def _ac_prog_cxx(requires = None):
    """Check that a C++ compiler is available.

    Original m4 example:
    ```m4
    AC_PROG_CXX
    AC_PROG_CXX([g++ clang++])
    ```

    Example:
    ```python
    macros.AC_PROG_CXX()
    ```

    Note:
        This is mostly a no-op in Bazel since the toolchain must be configured,
        but returns a check that will verify the compiler works.

    Args:
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    return _ac_try_compile(
        code = _AC_SIMPLE_MAIN_TEMPLATE,
        define = "HAVE_CXX_COMPILER",
        language = "cpp",
        requires = requires,
    )

# AC_CHECK_SIZEOF probe template.
#
# Source of truth:
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/types.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/types.m4
#   Macro: AC_CHECK_SIZEOF (uses _AC_CACHE_CHECK_INT → _AC_COMPUTE_INT_COMPILE)
#
# Upstream uses the negative-array-size trick wrapped in
# AC_LANG_BOOL_COMPILE_TRY: `static int test_array[1 - 2 * !(EXPR)]`
# where EXPR is `sizeof(TYPE) <= mid`, then binary-searches for the
# tightest bound. We share the exact same shape as
# _AC_COMPUTE_INT_TEMPLATE: the runner extracts `sizeof(TYPE)` from
# the `{sizeof(TYPE)}` marker, then bisects over `{lhs} < {rhs}`
# probes. The typedef variant `typedef int X[(EXPR) ? 1 : -1]` is
# equivalent to upstream's array trick — same compile-error mechanism,
# no storage, no -Wunused-variable concern. The MSVC switch/case
# variant matches _AC_COMPUTE_INT_TEMPLATE's MSVC path.
_AC_CHECK_SIZEOF_TEMPLATE = """
{}
#include <stddef.h>

{{$sizeof({})}}
#ifdef _MSC_VER
int main(void) {{
    switch(0) {{ case 0: break; case ({{lhs}} < {{rhs}}): break; }}
    return 0;
}}
#else
typedef int _sizeof_check_type[{{lhs}} < {{rhs}} ? 1 : -1];
int main(void) {{
    return 0;
}}
#endif
"""

def _ac_check_sizeof(
        type_name,
        *,
        name = None,
        define = None,
        includes = None,
        language = "c",
        copts = None,
        requires = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Check the size of a type.

    Original m4 example:
    ```m4
    AC_CHECK_SIZEOF([int])
    AC_CHECK_SIZEOF([size_t], [], [[#include <stddef.h>]])
    ```

    Example:
    ```python
    # Cache variable only (no define, no subst)
    macros.AC_CHECK_SIZEOF("int")
    # -> Creates cache variable: "ac_cv_sizeof_int"

    # Cache variable + define (explicit name)
    macros.AC_CHECK_SIZEOF("size_t", includes = ["#include <stddef.h>"], define = "SIZEOF_SIZE_T")
    # -> Creates cache variable: "ac_cv_sizeof_size_t"
    # -> Creates define: "SIZEOF_SIZE_T" in config.h
    ```

    Cross-Compile Warning:
        This macro is NOT cross-compile friendly. It requires compiling and
        running code to determine the size, which doesn't work when cross-compiling.

    Args:
        type_name: Name of the type (e.g., `int`, `size_t`, `void*`)
        name: Cache variable name (defaults to `ac_cv_sizeof_<TYPE>` following autoconf convention)
        define: Define behavior:
            - `None` (default): No define is created, only cache variable
            - `True`: Create define using the cache variable name (`name`)
            - `"SIZEOF_FOO"`: Create define with explicit name `SIZEOF_FOO` (implies `define=True`)
        includes: Optional list of header names to include (e.g. `["stddef.h"]`). Without it the
            probe compiles with autoconf's default includes (`AC_INCLUDES_DEFAULT`), as the macro does.
        language: Language to use for check (`"c"` or `"cpp"`)
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Appended after the autoconf toolchain's
            own copts so they take precedence on last-wins conflicts.
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        if_true: Value to use when check succeeds (currently not used for this check type).
        if_false: Value to use when check fails (currently not used for this check type).
        subst: Subst behavior:
            - `None` (default): No subst is created, only cache variable
            - `True`: Create subst using the cache variable name (`name`)
            - `"SIZEOF_FOO"`: Create subst with explicit name `SIZEOF_FOO` (implies `subst=True`)

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    # Generate cache variable name if not provided
    if not name:
        name = _get_cache_name_for_sizeof(type_name)

    # Handle define parameter
    define_name = None
    if define:
        if define == True:
            define_name = name
        else:
            define_name = define

    # Handle subst parameter
    subst_name = None
    if subst:
        if subst == True:
            subst_name = name
        else:
            subst_name = subst

    # As autoconf: the type is looked up with AC_INCLUDES_DEFAULT (`off_t` from
    # <sys/types.h>) unless the caller names the headers.
    header_code = _header_code_from_includes(includes) if includes else _AC_INCLUDES_DEFAULT

    code = _AC_CHECK_SIZEOF_TEMPLATE.format(header_code, type_name)

    check = {
        "code": code,
        # Always set define field (required by Check class)
        # Use define_name if provided, otherwise use cache variable name
        "define": define_name if define_name else name,
        "language": language,
        "name": name,  # Cache variable name
        "type": "sizeof",
    }

    if copts:
        check["copts"] = copts
    if requires:
        check["requires"] = requires

    if subst_name:
        check["subst"] = subst_name

    _add_conditionals(check, if_true, if_false)
    return make_check(check)

# AC_CHECK_ALIGNOF probe template.
#
# Source of truth:
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/types.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/types.m4
#   Macro: AC_CHECK_ALIGNOF
#
# Same shape as _AC_CHECK_SIZEOF_TEMPLATE / _AC_COMPUTE_INT_TEMPLATE:
# runner extracts `offsetof(struct align_check, x)` from the marker,
# then bisects. Value equals the alignment of TYPE.
_AC_CHECK_ALIGNOF_TEMPLATE = """
{}
#include <stddef.h>

struct align_check {{
    char c;
    {} x;
}};

{{$offsetof(struct align_check, x)}}
#ifdef _MSC_VER
int main(void) {{
    switch(0) {{ case 0: break; case ({{lhs}} < {{rhs}}): break; }}
    return 0;
}}
#else
typedef int _alignof_check_type[{{lhs}} < {{rhs}} ? 1 : -1];
int main(void) {{
    return 0;
}}
#endif
"""

def _ac_check_alignof(
        type_name,
        *,
        define = None,
        includes = None,
        language = "c",
        copts = None,
        requires = None,
        subst = None):
    """Check the alignment of a type.

    Original m4 example:
    ```m4
    AC_CHECK_ALIGNOF([int])
    AC_CHECK_ALIGNOF([double], [[#include <stddef.h>]])
    ```

    Example:
    ```python
    macros.AC_CHECK_ALIGNOF("int")
    macros.AC_CHECK_ALIGNOF("double", includes = ["stddef.h"])
    ```

    Cross-Compile Warning:
        This macro is NOT cross-compile friendly. It requires compiling and
        running code to determine the alignment, which doesn't work when cross-compiling.

    Args:
        type_name: Name of the type
        define: Custom define name (defaults to `ALIGNOF_<TYPE>`)
        includes: Optional list of header names to include (e.g. `["stddef.h"]`). Without it the
            probe compiles with autoconf's default includes (`AC_INCLUDES_DEFAULT`), as the macro does.
        language: Language to use for check (`"c"` or `"cpp"`)
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Appended after the autoconf toolchain's
            own copts so they take precedence on last-wins conflicts.
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    if not define:
        define = "ALIGNOF_" + type_name.upper().replace(" ", "_").replace("*", "P")

    header_code = _header_code_from_includes(includes) if includes else _AC_INCLUDES_DEFAULT  # as AC_CHECK_SIZEOF

    code = _AC_CHECK_ALIGNOF_TEMPLATE.format(header_code, type_name)

    # Generate cache variable name for alignof checks
    # Use define name as cache variable name (since there's no standard autoconf convention)
    cache_name = define

    check = {
        "code": code,
        "define": define,
        "language": language,
        "name": cache_name,  # Cache variable name (use define name)
        "type": "alignof",
    }
    if copts:
        check["copts"] = copts
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    return make_check(check)

# AC_CHECK_DECL probe template.
#
# Source of truth:
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/general.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/general.m4
#   Macro: _AC_CHECK_DECL_BODY
#
# Deviation from upstream: when SYMBOL is checked under C++, upstream
# emits a fabricated call (`(void) ((SYMBOL) 0& (0& (0));`) to handle
# overloaded symbols. We use `(void) SYMBOL;` in both branches, which
# is equivalent for non-overloaded symbols (the only kind we currently
# probe). Revisit if we ever need to probe C++ overloads.
_AC_CHECK_DECL_TEMPLATE = """\
{0}

int main(void) {{
#ifndef {1}
#ifdef __cplusplus
  (void) {1};
#else
  (void) {1};
#endif
#endif

  ;
  return 0;
}}
"""

def _ac_check_decl(
        symbol,
        *,
        name = None,
        define = None,
        includes = None,
        compile_defines = None,
        copts = None,
        language = "c",
        requires = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Check if a symbol is declared.

    Original m4 example:
    ```m4
    AC_CHECK_DECL([NULL], [AC_DEFINE([HAVE_DECL_NULL], [1])], [], [[#include <stddef.h>]])
    AC_CHECK_DECL([stdout], [AC_DEFINE([HAVE_DECL_STDOUT], [1])], [], [[#include <stdio.h>]])
    ```

    Example:
    ```python
    # Cache variable only (no define, no subst)
    macros.AC_CHECK_DECL("NULL", includes = ["stddef.h"])
    # -> Creates cache variable: "ac_cv_have_decl_NULL"

    # Cache variable + define (explicit name)
    macros.AC_CHECK_DECL("stdout", includes = ["stdio.h"], define = "HAVE_DECL_STDOUT")
    # -> Creates cache variable: "ac_cv_have_decl_stdout"
    # -> Creates define: "HAVE_DECL_STDOUT" in config.h
    ```

    Note:
        This is different from `AC_CHECK_SYMBOL` - it checks if something is
        declared (not just `#defined`).

        When no includes are specified, the standard default includes
        are used (AC_INCLUDES_DEFAULT from GNU Autoconf).

        Use header names like `"stdlib.h"` (not `"#include <stdlib.h>"`).

    Args:
        symbol: Name of the symbol to check
        name: Cache variable name (defaults to `ac_cv_have_decl_<SYMBOL>` following autoconf convention)
        define: Define behavior:
            - `None` (default): No define is created, only cache variable
            - `True`: Create define using the cache variable name (`name`)
            - `"HAVE_FOO"`: Create define with explicit name `HAVE_FOO` (implies `define=True`)
        includes: Optional list of header names to include (e.g. `["stdlib.h"]`).
            If not specified and `headers` is not specified, uses AC_INCLUDES_DEFAULT.
        compile_defines: Optional list of preprocessor define names from previous checks
            to add before includes (e.g., `["_GNU_SOURCE", "_DARWIN_C_SOURCE"]`).
            Each string must match the define name of a previous check. The values
            from those checks will be used automatically.
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Appended after the autoconf toolchain's
            own copts so they take precedence on last-wins conflicts.
        language: Language to use for check (`"c"` or `"cpp"`)
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        if_true: Value to use when check succeeds (currently not used for this check type).
        if_false: Value to use when check fails (currently not used for this check type).
        subst: Subst behavior:
            - `None` (default): No subst is created, only cache variable
            - `True`: Create subst using the cache variable name (`name`)
            - `"HAVE_FOO"`: Create subst with explicit name `HAVE_FOO` (implies `subst=True`)

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    # Generate cache variable name if not provided
    if not name:
        name = _get_cache_name_for_decl(symbol)

    # Handle define parameter
    define_name = None
    if define:
        if define == True:
            define_name = name
        else:
            define_name = define

    # Handle subst parameter
    subst_name = None
    if subst:
        if subst == True:
            subst_name = name
        else:
            subst_name = subst

    if includes:
        header_code = _header_code_from_includes(includes)
    else:
        header_code = _AC_INCLUDES_DEFAULT

    code = _AC_CHECK_DECL_TEMPLATE.format(header_code, symbol)

    check = {
        "code": code,
        # Always set define field (required by Check class)
        # Use define_name if provided, otherwise use cache variable name
        "define": define_name if define_name else name,
        "define_value": 1,
        "language": language,
        "name": name,  # Cache variable name
        "type": "decl",
    }

    # Set define_value_fail: when if_false is None use default (0 when define_name set);
    # otherwise use the provided value.
    if if_false == None:
        if define_name:
            check["define_value_fail"] = 0
    else:
        check["define_value_fail"] = if_false

    if subst_name:
        check["subst"] = subst_name
    if compile_defines:
        check["compile_defines"] = compile_defines
    if copts:
        check["copts"] = copts
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    _add_conditionals(check, if_true, if_false)
    return make_check(check)

# AC_CHECK_MEMBER probe template.
#
# Source of truth:
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/types.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/types.m4
#   Macro: _AC_CHECK_MEMBER_BODY
#
# Deviation from upstream: autoconf does two compiles — first
# `if (ac_aggr.MEMBER)` (requires the member be bool-convertible), then
# falls back to `if (sizeof ac_aggr.MEMBER)` for non-bool-convertible
# types like arrays. We use `offsetof()` which works for ANY member
# type in one compile, so the upstream fallback is unnecessary.
#
# The `static` qualifier on the aggregate variable defeats
# `-Wunused-variable -Werror` since the variable is otherwise unused
# (offsetof operates on the type, not the instance — but declaring the
# variable also serves as a "the type is concrete" check). The
# alternative `(void)s;` works too but is slightly noisier in C.
_AC_CHECK_MEMBER_TEMPLATE = """
{}
#include <stddef.h>

int main(void) {{
    static {} s;
    (void)s;
    return offsetof({}, {});
}}
"""

def _ac_check_member(
        aggregate_member,
        *,
        name = None,
        define = None,
        includes = None,
        language = "c",
        compile_defines = None,
        copts = None,
        requires = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Check if a struct or union has a member.

    Original m4 example:
    ```m4
    AC_CHECK_MEMBER([struct stat.st_rdev], [AC_DEFINE([HAVE_STRUCT_STAT_ST_RDEV], [1])], [], [[#include <sys/stat.h>]])
    AC_CHECK_MEMBER([struct tm.tm_zone], [AC_DEFINE([HAVE_STRUCT_TM_TM_ZONE], [1])], [], [[#include <time.h>]])
    ```

    Example:
    ```python
    macros.AC_CHECK_MEMBER("struct stat.st_rdev", includes = ["sys/stat.h"])
    macros.AC_CHECK_MEMBER("struct tm.tm_zone", includes = ["time.h"])
    ```

    Args:
        aggregate_member: Struct or union name with (e.g., `struct stat.st_rdev`)
        name: Cache variable name (defaults to `ac_cv_member_aggregate_member` following autoconf convention)
        define: Custom define name (defaults to `HAVE_<AGGREGATE>_<MEMBER>`)
        includes: Optional list of header names to include (e.g. `["sys/stat.h"]`)
        language: Language to use for check (`"c"` or `"cpp"`)
        compile_defines: Optional list of preprocessor define names from previous checks
            to add before includes (e.g., `["_GNU_SOURCE", "_DARWIN_C_SOURCE"]`).
            Each string must match the define name of a previous check. The values
            from those checks will be used automatically.
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Appended after the autoconf toolchain's
            own copts so they take precedence on last-wins conflicts.
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        if_true: Value to use when check succeeds (currently not used for this check type).
        if_false: Value to use when check fails (currently not used for this check type).
        subst: If True, automatically create a substitution variable with the same name
            that will be set to "1" if the check succeeds, "0" if it fails.

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    aggregate, _, member = aggregate_member.partition(".")
    agg_clean = aggregate.replace(" ", "_").replace(".", "_")
    mem_clean = member.replace(".", "_")

    if not name:
        name = "ac_cv_member_{}_{}".format(agg_clean, mem_clean)

    # Autoconf's AC_CHECK_MEMBER falls back to AC_INCLUDES_DEFAULT, under which
    # `struct stat` and `struct tm` are visible without an explicit include.
    header_code = _header_code_from_includes(includes) if includes else _AC_INCLUDES_DEFAULT

    code = _AC_CHECK_MEMBER_TEMPLATE.format(header_code, aggregate, aggregate, member)

    check = {
        "code": code,
        "language": language,
        "name": name,
        "type": "member",
    }
    if compile_defines:
        check["compile_defines"] = compile_defines
    if copts:
        check["copts"] = copts
    if requires:
        check["requires"] = requires

    if define != None:
        check["define"] = define
    if subst != None:
        check["subst"] = subst

    _add_conditionals(check, if_true, if_false)
    return make_check(check)

# AC_COMPUTE_INT probe template — compile-time binary search.
#
# Source of truth:
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/general.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/general.m4
#   Macros: _AC_COMPUTE_INT_COMPILE, AC_LANG_BOOL_COMPILE_TRY(C)
#
# Upstream uses a single negative-array-size probe uniformly:
#   static int test_array[1 - 2 * !(EXPR)];
#   test_array[0] = 0; return test_array[0];
# (the assignment/return defeats -Wunused-variable -Werror).
#
# Deviation from upstream: we use a typedef variant on gcc/clang and a
# switch-case duplicate-label variant on MSVC. The MSVC variant exists
# because MSVC's `typedef int X[(EXPR) ? 1 : -1]` does not reliably
# reject non-constant expressions (a real concern for AC_COMPUTE_INT
# which is used with arbitrary expressions, not just sizeof); the
# `case (EXPR):` trick relies on case labels requiring an integer
# constant expression in every C standard, so MSVC consistently rejects
# non-constants. Verify on a real MSVC toolchain before consolidating.
# Refs:
#   https://learn.microsoft.com/en-us/cpp/build/reference/std-specify-language-standard-version
_AC_COMPUTE_INT_TEMPLATE = """
{}
{{${}}}
#ifdef _MSC_VER
int main(void) {{
    switch(0) {{ case 0: break; case ({{lhs}} < {{rhs}}): break; }}
    return 0;
}}
#else
typedef int _array_with_length[{{lhs}} < {{rhs}} ? 1 : -1];
int main(void) {{
    return 0;
}}
#endif
"""

def _ac_compute_int(
        define,
        expression,
        *,
        includes = None,
        language = "c",
        copts = None,
        requires = None,
        subst = None):
    """Compute an integer value at compile time.

    Original m4 example:
    ```m4
    AC_COMPUTE_INT([SIZEOF_INT], [sizeof(int)])
    AC_COMPUTE_INT([MAX_VALUE], [1 << 16])
    ```

    Example:
    ```python
    macros.AC_COMPUTE_INT("SIZEOF_INT", "sizeof(int)")
    macros.AC_COMPUTE_INT("MAX_VALUE", "1 << 16")
    ```

    Cross-Compile Warning:
        This macro is NOT cross-compile friendly. It requires compiling and
        running code to compute the value, which doesn't work when cross-compiling.

    Args:
        define: Define name for the result (first arg to match autoconf)
        expression: C expression that evaluates to an integer (second arg)
        includes: Optional list of header names to include (e.g. `["stdlib.h"]`)
        language: Language to use for check (`"c"` or `"cpp"`)
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Appended after the autoconf toolchain's
            own copts for every probe in the binary-search loop.
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    header_code = _header_code_from_includes(includes) if includes else ""

    code = _AC_COMPUTE_INT_TEMPLATE.format(header_code, expression)

    # Generate cache variable name for compute_int checks
    # Use define name as cache variable name (since there's no standard autoconf convention)
    cache_name = define

    check = {
        "code": code,
        "define": define,
        "language": language,
        "name": cache_name,  # Cache variable name (use define name)
        "type": "compute_int",
    }
    if copts:
        check["copts"] = copts
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    return make_check(check)

# AC_C_RESTRICT probe template.
#
# Source of truth:
#   https://git.savannah.gnu.org/cgit/autoconf.git/tree/lib/autoconf/c.m4?h=v2.72
#   GitHub mirror: https://github.com/autotools-mirror/autoconf/blob/v2.72/lib/autoconf/c.m4
#   Macro: AC_C_RESTRICT
#
# Simplified vs upstream: autoconf probes several `restrict` use shapes
# (function-prototype parameter, etc.) and falls back through __restrict
# and __restrict__ keywords. We test the most direct shape — a local
# `int *restrict ptr` — which all current gcc/clang/MSVC support.
# Functionally equivalent for our use case; if we ever need the
# fallback keyword detection, port that logic here.
_AC_C_RESTRICT_TEMPLATE = """\
int main(void) {
    int *restrict ptr = (int*)0x1000;
    return (int)ptr;
}
"""

def _ac_c_restrict(
        define = "restrict",
        language = "c",
        requires = None,
        subst = None):
    """Check if the compiler supports restrict keyword.

    Original m4 example:
    ```m4
    AC_C_RESTRICT
    ```

    Example:
    ```python
    checks.AC_C_RESTRICT()
    ```

    Note:
        If restrict is not supported, the define is set to empty string.

    Args:
        define: Define name (defaults to `restrict`)
        language: Language to use for check (`"c"` or `"cpp"`)
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    check = {
        "code": _AC_C_RESTRICT_TEMPLATE,
        "define": define,
        "define_value": "restrict",  # Value to use if check succeeds
        "define_value_fail": "",  # Value to use if check fails
        "language": language,
        "name": "restrict",
        "type": "compile",
    }
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    return make_check(check)

def _ac_prog_cc_c_o(
        define = "NO_MINUS_C_MINUS_O",
        language = "c",
        requires = None,
        subst = None):
    """Check if the compiler supports -c and -o flags simultaneously.

    Original m4 example:
    ```m4
    AC_PROG_CC_C_O
    ```

    Example:
    ```python
    macros.AC_PROG_CC_C_O()
    ```

    Note:
        If the compiler does NOT support both flags together, the define is set.

    Args:
        define: Define name (defaults to `"NO_MINUS_C_MINUS_O"`)
        language: Language to use for check (`"c"` or `"cpp"`)
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    # This is a bit tricky to test in Bazel since we don't directly control
    # the compiler invocation. We'll test by trying to compile a simple program
    # and assume that if compilation succeeds, the flags work.

    check = {
        "code": _AC_SIMPLE_MAIN_TEMPLATE,
        "define": define,
        "define_value": None,  # If flags work, don't define NO_MINUS_C_MINUS_O
        "define_value_fail": "",  # If flags don't work, define NO_MINUS_C_MINUS_O with empty value
        "language": language,
        "name": "cc_c_o",
        "type": "compile",
    }
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    return make_check(check)

def _ac_check_c_compiler_flag(
        flag,
        define = None,
        language = "c",
        requires = None,
        subst = None):
    """Check if the C compiler supports a specific flag.

    Original m4 example:
    ```m4
    AC_CHECK_C_COMPILER_FLAG([-Wall], [CFLAGS="$CFLAGS -Wall"])
    ```

    Example:
    ```python
    macros.AC_CHECK_C_COMPILER_FLAG("-Wall")
    macros.AC_CHECK_C_COMPILER_FLAG("-std=c99")
    ```

    Args:
        flag: Compiler flag to test (e.g., `"-Wall"`, `"-std=c99"`): one option, passed to the
            compiler as a single argument.
        define: Custom define name (defaults to `HAVE_FLAG_<FLAG>`)
        language: Language to use for check (`"c"` or `"cpp"`)
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    clean_flag = flag.replace("-", "_").replace("=", "_").replace("+", "_").replace("/", "_").replace(":", "_")

    if not define:
        # Clean up the flag name for the define
        # Replace special characters with underscores for valid C macro names
        define = "HAVE_FLAG_" + clean_flag.upper()

    check = {
        "code": _AC_SIMPLE_MAIN_TEMPLATE,
        # The flag under test, as one argument: what the program is compiled with, and what
        # tells one flag check from another in a check's content key.
        "copts": [flag],
        "define": define,
        "language": language,
        "name": "flag_" + clean_flag,
        "type": "compile",
    }
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    return make_check(check)

def _ac_check_cxx_compiler_flag(
        flag,
        define = None,
        language = "cpp",
        requires = None,
        subst = None):
    """Check if the C++ compiler supports a specific flag.

    Original m4 example:
    ```m4
    AC_CHECK_CXX_COMPILER_FLAG([-std=c++17], [CXXFLAGS="$CXXFLAGS -std=c++17"])
    ```

    Example:
    ```python
    macros.AC_CHECK_CXX_COMPILER_FLAG("-std=c++17")
    macros.AC_CHECK_CXX_COMPILER_FLAG("-Wall")
    ```

    Args:
        flag: Compiler flag to test (e.g., `"-Wall"`, `"-std=c++17"`): one option, passed to the
            compiler as a single argument.
        define: Custom define name (defaults to `HAVE_FLAG_<FLAG>`)
        language: Language to use for check (`"c"` or `"cpp"`)
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    clean_flag = flag.replace("-", "_").replace("=", "_").replace("+", "_").replace("/", "_").replace(":", "_")

    if not define:
        # Clean up the flag name for the define
        # Replace special characters with underscores for valid C macro names
        define = "HAVE_FLAG_" + clean_flag.upper()

    check = {
        "code": _AC_SIMPLE_MAIN_TEMPLATE,
        # The flag under test, as one argument: what the program is compiled with, and what
        # tells one flag check from another in a check's content key.
        "copts": [flag],
        "define": define,
        "language": language,
        "name": "flag_" + clean_flag,
        "type": "compile",
    }
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    return make_check(check)

def _ac_check_lib(
        library,
        function,
        *,
        name = None,
        define = None,
        code = None,
        language = "c",
        copts = None,
        linkopts = None,
        requires = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Check for a function in a library.

    Original m4 example:
    ```m4
    AC_CHECK_LIB([m], [cos])
    AC_CHECK_LIB([pthread], [pthread_create])
    ```

    Example:
    ```python
    macros.AC_CHECK_LIB("m", "cos")
    macros.AC_CHECK_LIB("pthread", "pthread_create")
    ```

    Note:
        This checks if the specified function is available in the given library.
        It attempts to link against `-l<library>` to verify the library provides
        the function.

        GNU Autoconf treats `function = "main"` specially. The generated program
        supplies its own `main`, so this form tests whether the complete link
        command accepts `-l<library>`; it does not require the library to export
        a symbol named `main`.

    Args:
        library: Library name without the `-l` prefix (e.g., `"m"`, `"pthread"`)
        function: Function name to check for in the library (e.g., `"cos"`, `"pthread_create"`)
        name: The name of the cache variable. Defaults to `ac_cv_lib_library_function`
        define: Custom define name (defaults to `HAVE_LIB<LIBRARY>`)
        code: Custom code to compile and link (optional)
        language: Language to use for check (`"c"` or `"cpp"`)
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Appended after the autoconf toolchain's
            own copts so they take precedence on last-wins conflicts.
        linkopts: Optional list of extra linker flags for this check
            (e.g., `["-pthread"]`). Appended after the toolchain's link
            flags AND after the `-l<library>` argument.
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        if_true: Value to use when check succeeds (currently not used for this check type).
        if_false: Value to use when check fails (currently not used for this check type).
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    clean_func = function.replace("-", "_")
    clean_lib = library.replace("-", "_")
    if not name:
        name = "ac_cv_lib_{}_{}".format(clean_lib, clean_func)

    if not define:
        define = "HAVE_LIB" + clean_lib.upper()

    check = {
        "define": define,
        "language": language,
        "library": library,
        "name": name,
        "type": "lib",
    }

    # If custom code is provided, use it; otherwise generate default function check code
    if code != None:
        check["code"] = code
    else:
        check["code"] = _library_function_link_test_code(function, language)
    if copts:
        check["copts"] = copts
    if linkopts:
        check["linkopts"] = linkopts
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    _add_conditionals(check, if_true, if_false)
    return make_check(check)

def _ac_search_libs(
        function,
        libraries,
        *,
        name = None,
        code = None,
        language = "c",
        copts = None,
        linkopts = None,
        requires = None,
        subst = None):
    """Search for a function in libc, then in a list of libraries.

    Mirrors GNU autoconf's AC_SEARCH_LIBS. The checker tries linking the
    function without any extra library first, then with each library in order.

    For `function = "main"`, the generated program supplies its own `main`.
    Consequently, a working linker succeeds on the initial no-library attempt
    and no candidate library is selected, matching GNU Autoconf.

    When `subst` is specified, a substitution variable is produced with the
    library flag value: `""` if the function is in libc or not found,
    `"-l<lib>"` if found in a library.

    Original m4 example:
    ```m4
    AC_SEARCH_LIBS([clock_gettime], [rt posix4])
    ```

    Example:
    ```python
    checks.AC_SEARCH_LIBS("clock_gettime", ["rt", "posix4"],
                          subst = "CLOCK_TIME_LIB")
    ```

    Args:
        function: Function name to search for (e.g., "clock_gettime")
        libraries: List of library names (without -l prefix) to try in order
            (e.g., ["rt", "posix4"])
        name: Cache variable name. Defaults to "ac_cv_search_<function>".
        code: Custom code to compile and link (optional).
        language: Language to use for check ("c" or "cpp").
        copts: Optional list of extra compiler flags for this check
            (e.g., `["-std=c11"]`). Applied to every link attempt in the
            search loop.
        linkopts: Optional list of extra linker flags for this check
            (e.g., `["-pthread"]`). Applied to every link attempt; appended
            after the optional `-l<library>` argument.
        requires: Requirements that must be met for this check to run.
        subst: Substitution variable name for the library flag result.

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    clean_func = function.replace("-", "_")
    if not name:
        name = "ac_cv_search_{}".format(clean_func)

    check = {
        "language": language,
        "libraries": libraries,
        "name": name,
        "type": "search_libs",
    }

    if code != None:
        check["code"] = code
    else:
        check["code"] = _library_function_link_test_code(function, language)

    if copts:
        check["copts"] = copts
    if linkopts:
        check["linkopts"] = linkopts
    if requires:
        check["requires"] = requires

    if subst != None:
        check["subst"] = subst

    return make_check(check)

def _ac_define_common(
        define,
        value = 1,
        requires = None,
        condition = None,
        if_true = 1,
        if_false = 0,
        subst = None):
    """Define a configuration macro.

    Args:
        define: Define name (e.g., `"CUSTOM_VALUE"`)
        value: Value to assign when no condition is specified (defaults to `"1"`)
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        condition: Selects which value to use: `if_true` when condition is true,
            `if_false` when false. Does not affect whether the check runs.
        if_true: Value when condition is true (requires `condition`).
        if_false: Value when condition is false (requires `condition`).
            Use `None` to not define the macro when condition is false.
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        The raw check data
    """

    # Validate that select() is not used
    _validate_not_select(value, "value", "AC_DEFINE")
    _validate_not_select(if_true, "if_true", "AC_DEFINE")
    _validate_not_select(if_false, "if_false", "AC_DEFINE")

    # Function-like macro args (e.g. "FOO(a, b)") mustn't leak into the cache
    # variable name — the cache name is used verbatim as a Bazel filename.
    check = {
        "code": "",
        "define": define,
        "language": "c",
        "name": "ac_cv_define_{}".format(strip_macro_args(define)),
        "type": "define",
    }

    if subst != None:
        check["subst"] = subst

    if requires:
        check["requires"] = requires

    if condition:
        check["condition"] = condition
        check["define_value"] = if_true
        check["define_value_fail"] = if_false

    else:
        check["define_value"] = value
        check["define_value_fail"] = value

    return check

def _ac_define(
        define,
        value = 1,
        requires = None,
        condition = None,
        if_true = 1,
        if_false = 0,
        subst = None):
    """Define a configuration macro.

    Original m4 example:
    ```m4
    AC_DEFINE([CUSTOM_VALUE], [42])
    AC_DEFINE([ENABLE_FEATURE], [1])
    AC_DEFINE([PROJECT_NAME], ["MyProject"])
    AC_DEFINE([EMPTY_VALUE], [])
    ```

    Conditional example (m4):
    ```m4
    if test $gl_cv_foo = yes; then
      AC_DEFINE([FOO_WORKS], [1])
    fi
    ```

    Example:
    ```python
    # Simple (always define)
    macros.AC_DEFINE("CUSTOM_VALUE", "42")

    # Conditional (define based on another check's result)
    macros.AC_DEFINE(
        "FOO_WORKS",
        condition = "HAVE_FOO",
        if_true = "1",      # Value when HAVE_FOO is true
        if_false = None,    # Don't define when HAVE_FOO is false
    )
    ```

    Note:
        This is equivalent to GNU Autoconf's AC_DEFINE macro. When used without
        `condition`, it creates a define that will always be set. When used with
        `condition`, the define is set based on the condition's result.

        **Condition Resolution**: If `condition` references a cache variable (e.g.,
        `condition="ac_cv_header_foo_h"`), it's evaluated as a truthy check:
        - Condition is `true` if the check succeeded AND the value is truthy (non-empty, non-zero)
        - Condition is `false` if the check failed OR the value is falsy (empty, "0")
        - If condition includes a comparison (e.g., `condition="ac_cv_header_foo_h==1"`),
          it performs value comparison instead.

    Args:
        define: Define name (e.g., `"CUSTOM_VALUE"`)
        value: Value to assign when no condition is specified (defaults to `"1"`)
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        condition: Selects which value to use: `if_true` when condition is true,
            `if_false` when false. Does not affect whether the check runs.
        if_true: Value when condition is true (requires `condition`).
        if_false: Value when condition is false (requires `condition`).
            Use `None` to not define the macro when condition is false.
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    return make_check(_ac_define_common(
        define = define,
        value = value,
        requires = requires,
        condition = condition,
        if_true = if_true,
        if_false = if_false,
        subst = subst,
    ))

def _ac_define_unquoted(
        define,
        value = 1,
        requires = None,
        condition = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Define a configuration macro without quoting (AC_DEFINE_UNQUOTED).

    Original m4 example:
    ```m4
    AC_DEFINE_UNQUOTED([ICONV_CONST], [$iconv_arg1])
    AC_DEFINE_UNQUOTED([VERSION], ["$PACKAGE_VERSION"])
    ```

    This is similar to AC_DEFINE, but with one key difference:
    - AC_DEFINE with empty value generates: `#define NAME /**/`
    - AC_DEFINE_UNQUOTED with empty value generates: `#define NAME ` (trailing space)

    Example:
    ```python
    # Simple (always define)
    macros.AC_DEFINE_UNQUOTED("ICONV_CONST", "")

    # Conditional (define based on another check's result)
    macros.AC_DEFINE_UNQUOTED(
        "ICONV_CONST",
        condition = "_gl_cv_iconv_nonconst",
        if_true = "",      # Empty value - will generate "#define ICONV_CONST " (trailing space)
        if_false = "const",  # Non-empty value
    )
    ```

    Note:
        This is equivalent to GNU Autoconf's AC_DEFINE_UNQUOTED macro. The main
        difference from AC_DEFINE is how empty values are rendered in config.h:
        AC_DEFINE uses `/**/` while AC_DEFINE_UNQUOTED uses a trailing space.

    Args:
        define: Define name (e.g., `"ICONV_CONST"`)
        value: Value to assign when no condition is specified (defaults to `"1"`)
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        condition: Selects which value to use: `if_true` when condition is true,
            `if_false` when false. Does not affect whether the check runs.
        if_true: Value when condition is true (requires `condition`).
        if_false: Value when condition is false (requires `condition`).
            Use `None` to not define the macro when condition is false.
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    check = _ac_define_common(
        define = define,
        value = value,
        requires = requires,
        condition = condition,
        if_true = if_true,
        if_false = if_false,
        subst = subst,
    )

    check["unquote"] = True

    return make_check(check)

def _ac_subst(
        variable,
        value = 1,
        requires = None,
        condition = None,
        if_true = 1,
        if_false = 0):
    """Substitute a variable value (equivalent to AC_SUBST in GNU Autoconf).

    Original m4 example:
    ```m4
    HAVE_DECL_WCSDUP=1;   AC_SUBST([HAVE_DECL_WCSDUP])
    HAVE_DECL_WCWIDTH=1;  AC_SUBST([HAVE_DECL_WCWIDTH])
    ```

    Conditional example (m4):
    ```m4
    if test $gl_cv_sys_struct_lconv_ok = no; then
      REPLACE_STRUCT_LCONV=1
    else
      REPLACE_STRUCT_LCONV=0
    fi
    AC_SUBST([REPLACE_STRUCT_LCONV])
    ```

    Example:
    ```python
    # Simple (always set)
    macros.AC_SUBST("HAVE_DECL_WCSDUP", "1")

    # Conditional (set based on another check's result)
    macros.AC_SUBST(
        "REPLACE_STRUCT_LCONV",
        condition = "HAVE_STRUCT_LCONV_OK",
        if_true = "0",    # Value when condition is true
        if_false = "1",   # Value when condition is false
    )
    ```

    Note:
        **Condition Resolution**: If `condition` references a cache variable (e.g.,
        `condition="ac_cv_header_foo_h"`), it's evaluated as a truthy check:
        - Condition is `true` if the check succeeded AND the value is truthy (non-empty, non-zero)
        - Condition is `false` if the check failed OR the value is falsy (empty, "0")
        - If condition includes a comparison (e.g., `condition="ac_cv_header_foo_h==1"`),
          it performs value comparison instead.

        In GNU Autoconf, `AC_SUBST` is used to substitute shell variables into
        Makefiles and template files (replacing `@VAR@` patterns). When used
        without `condition`, it always sets the variable. When used with
        `condition`, the value depends on the condition's result.

    Args:
        variable: Variable name (e.g., `"LIBRARY_PATH"`)
        value: Value to assign when no condition is specified (defaults to `"1"`)
        requires: Requirements that must be met for this check to run.
            Can be define names (e.g., `"HAVE_FOO"`), negated (e.g., `"!HAVE_FOO"`),
            or value-based (e.g., `"REPLACE_FSTAT==1"`, `"REPLACE_FSTAT!=0"`).
        condition: Selects which value to use: `if_true` when condition is true,
            `if_false` when false. Does not affect whether the check runs.
        if_true: Value when condition is true (requires `condition`).
        if_false: Value when condition is false (requires `condition`).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """

    # Validate that select() is not used
    _validate_not_select(value, "value", "AC_SUBST")
    _validate_not_select(if_true, "if_true", "AC_SUBST")
    _validate_not_select(if_false, "if_false", "AC_SUBST")

    check = {
        "code": "",
        "language": "c",
        "name": "ac_cv_subst_{}".format(variable),
        "subst": variable,
        "type": "m4_variable",
    }

    if requires:
        check["requires"] = requires

    if condition:
        check["condition"] = condition
        check["define_value"] = if_true
        check["define_value_fail"] = if_false
    else:
        check["define_value"] = value
        check["define_value_fail"] = value

    return make_check(check)

def _ac_fail(
        define,
        *,
        name = None,
        subst = None):
    """A check that always fails, producing /* #undef NAME */ in config.h.

    This is useful for platform-specific checks (like WORDS_BIGENDIAN) where
    the value is only defined on some platforms but should result in an
    explicit #undef on others.

    Original m4 example:
    ```m4
    dnl AC_C_BIGENDIAN sets WORDS_BIGENDIAN=1 on big-endian platforms.
    dnl On little-endian platforms it is left undefined.
    ```

    Example:
    ```python
    # In a select() for the default (little-endian) case:
    checks.AC_FAIL("WORDS_BIGENDIAN")
    # -> Produces /* #undef WORDS_BIGENDIAN */ in config.h
    ```

    Args:
        define: Define name to produce an #undef for (e.g., `"WORDS_BIGENDIAN"`).
        name: Cache variable name (defaults to `ac_cv_fail_<DEFINE>`).
        subst: If True, mark as a substitution variable (for @VAR@ replacement in subst.h).

    Returns:
        A JSON-encoded check string for use with the autoconf rule.
    """
    if not name:
        name = "ac_cv_fail_{}".format(define)

    check = {
        "code": "",
        "define": define,
        "language": "c",
        "name": name,
        "type": "fail",
    }

    if subst != None:
        check["subst"] = subst

    return make_check(check)

def _m4_variable(
        define,
        value = 1,
        requires = None,
        condition = None,
        if_true = None,
        if_false = None):
    """Define a configuration M4 variable.

    Original m4 example:
    ```m4
    REPLACE_FOO=1
    ```

    Conditional example (m4):
    ```m4
    if test $HAVE_FOO = yes; then
      REPLACE_FOO=0
    else
      REPLACE_FOO=1
    fi
    ```

    Example:
    ```python
    # Simple (always set)
    macros.M4_VARIABLE("REPLACE_FOO", "1")

    # Conditional (set based on another check's result)
    macros.M4_VARIABLE(
        "REPLACE_FOO",
        condition = "HAVE_FOO",
        if_true = "0",    # Value when HAVE_FOO is true
        if_false = "1",   # Value when HAVE_FOO is false
    )
    ```

    Note:
        This is similar to `AC_SUBST` but is useful for tracking the difference
        between actual `AC_DEFINE` values and M4 shell variables used in macros.
        Unlike `AC_SUBST`, this does not set `subst=true` by default.

    Args:
        define: Define name (e.g., `"REPLACE_FOO"`)
        value: Value to assign when no condition is specified (defaults to `"1"`)
        requires: List of requirements that must be met before this check runs.
            Can be simple define names (e.g., `"HAVE_FOO"`) or value-based
            requirements (e.g., `"REPLACE_FSTAT=1"` to require specific value)
        condition: Selects which value to use: `if_true` when condition is true,
            `if_false` when false. Does not affect whether the check runs.
        if_true: Value when condition is true (requires `condition`).
        if_false: Value when condition is false (requires `condition`).

    Returns:
        A JSON-encoded check string for use with the m4 rule.
    """

    # Validate that select() is not used
    _validate_not_select(value, "value", "M4_VARIABLE")
    _validate_not_select(if_true, "if_true", "M4_VARIABLE")
    _validate_not_select(if_false, "if_false", "M4_VARIABLE")

    check = {
        "code": _AC_SIMPLE_MAIN_TEMPLATE,
        "define": define,
        "language": "c",
        "name": define,
        "subst": None,  # M4_VARIABLE is never a substitution variable - use AC_SUBST for that
        "type": "m4_variable",  # Compute value for requires but don't generate output (config.h or subst.h)
    }

    if requires:
        check["requires"] = requires

    if condition:
        check["condition"] = condition
        check["define_value"] = if_true

        # Only set define_value_fail if if_false is explicitly provided (not None)
        # This allows conditional m4 variables to not be created when condition is false
        if if_false != None:
            check["define_value_fail"] = if_false
    else:
        check["define_value"] = value
        check["define_value_fail"] = value

    return make_check(check)

# ============================================================================
# Plural check macros (AC_CHECK_DECLS, AC_CHECK_HEADERS, etc.)
# These return lists of checks with automatically generated define names
# ============================================================================

def _get_define_name_for_decl(symbol):
    """Generate define name for AC_CHECK_DECL following autoconf convention.

    Args:
        symbol: Symbol name (e.g., "NULL", "stdout")

    Returns:
        Define name (e.g., "HAVE_DECL_NULL", "HAVE_DECL_STDOUT")
    """
    normalized = _normalize_for_cache_name(symbol)
    return "HAVE_DECL_" + normalized.upper()

def _get_define_name_for_header(header):
    """Generate define name for AC_CHECK_HEADER following autoconf convention.

    Args:
        header: Header name (e.g., "stdio.h", "sys/stat.h")

    Returns:
        Define name (e.g., "HAVE_STDIO_H", "HAVE_SYS_STAT_H")
    """
    normalized = header.replace("/", "_").replace(".", "_").replace("-", "_").replace(" ", "_").replace("*", "P").upper()
    return "HAVE_" + normalized

def _get_define_name_for_func(function):
    """Generate define name for AC_CHECK_FUNC following autoconf convention.

    Args:
        function: Function name (e.g., "printf", "malloc")

    Returns:
        Define name (e.g., "HAVE_PRINTF", "HAVE_MALLOC")
    """
    normalized = _normalize_for_cache_name(function)
    return "HAVE_" + normalized.upper()

def _get_define_name_for_type(type_name):
    """Generate define name for AC_CHECK_TYPE following autoconf convention.

    Args:
        type_name: Type name (e.g., "size_t", "pthread_t")

    Returns:
        Define name (e.g., "HAVE_SIZE_T", "HAVE_PTHREAD_T")
    """
    normalized = _normalize_for_cache_name(type_name)
    return "HAVE_" + normalized.upper()

def _ac_check_decls(
        symbols,
        *,
        includes = None,
        compile_defines = None,
        language = "c",
        requires = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Check multiple declarations, creating HAVE_DECL_<SYMBOL> defines (AC_CHECK_DECLS).

    GNU Autoconf's AC_CHECK_DECLS(symbol, ...) checks whether each symbol is
    declared (e.g. in a header). This macro runs AC_CHECK_DECL for each symbol
    and sets define names HAVE_DECL_<SYMBOL> following autoconf conventions.

    Upstream:
    https://www.gnu.org/savannah-checkouts/gnu/autoconf/manual/autoconf-2.72/autoconf.html#index-AC_005fCHECK_002dDECL

    M4 example (configure.ac):
      AC_CHECK_DECLS([NULL, stdout, stderr], [], [], [[#include <stdio.h>]])
      AC_CHECK_DECL([NULL], [AC_DEFINE([HAVE_DECL_NULL], [1])], [], [[#include <stddef.h>]])

    Bazel example (use `#include <foo>` in includes):
      load("//autoconf:checks.bzl", "macros")
      macros.AC_CHECK_DECLS(["NULL", "stdout", "stderr"], includes = ["#include <stdio.h>"])
      # Defines: HAVE_DECL_NULL, HAVE_DECL_STDOUT, HAVE_DECL_STDERR

    Args:
        symbols: List of symbol names to check.
        includes: Optional list of include directives (e.g. ["#include <stdio.h>"]).
        compile_defines: Optional list of preprocessor define names (applies to all checks).
        language: Language to use for checks (`"c"` or `"cpp"`).
        requires: Requirements that must be met (applies to all checks).
        if_true: Value to use when check succeeds (applies to all checks).
        if_false: Value to use when check fails (applies to all checks).
        subst: Subst behavior (applies to all checks).

    Returns:
        List of JSON-encoded check strings.
    """
    if not symbols:
        return []

    checks = []
    for symbol in symbols:
        define_name = _get_define_name_for_decl(symbol)
        subst_name = subst
        if subst_name == True:
            subst_name = define_name
        check = _ac_check_decl(
            symbol,
            define = define_name,
            includes = includes,
            compile_defines = compile_defines,
            language = language,
            requires = requires,
            if_true = if_true,
            if_false = if_false,
            subst = subst_name,
        )
        checks.append(check)

    return checks

def _ac_check_headers(
        headers,
        *,
        language = "c",
        includes = None,
        compile_defines = None,
        requires = None):
    """Check multiple headers, creating HAVE_<HEADER> defines (AC_CHECK_HEADERS).

    GNU Autoconf's AC_CHECK_HEADERS(header, ...) checks whether each header can
    be compiled. This macro runs AC_CHECK_HEADER for each header and sets
    HAVE_<HEADER_UPPER> (e.g. HAVE_STDIO_H) following autoconf conventions.
    Header names are turned into include directives as #include <header>.

    Upstream:
    https://www.gnu.org/savannah-checkouts/gnu/autoconf/manual/autoconf-2.72/autoconf.html#index-AC_005fCHECK_002dHEADERS

    Original m4 example:
    ```m4
    AC_CHECK_HEADERS([stdio.h, stdlib.h, string.h])
    ```

    Example:
    ```python
    load("//autoconf:checks.bzl", "macros")
    macros.AC_CHECK_HEADERS(["stdio.h", "stdlib.h", "string.h"])
    # Defines: HAVE_STDIO_H, HAVE_STDLIB_H, HAVE_STRING_H
    ```

    Args:
        headers: List of header names to check (e.g. "sys/stat.h").
        language: Language to use for checks (`"c"` or `"cpp"`).
        includes: Optional list of include directives (e.g. ["#include <stdio.h>"]).
        compile_defines: Optional list of preprocessor define names (applies to all checks).
        requires: Requirements that must be met (applies to all checks).

    Returns:
        List of JSON-encoded check strings.
    """
    if not headers:
        return []

    checks = []
    for header in headers:
        define_name = _get_define_name_for_header(header)
        check = _ac_check_header(
            header,
            define = define_name,
            language = language,
            includes = includes,
            compile_defines = compile_defines,
            requires = requires,
        )
        checks.append(check)

    return checks

def _ac_check_funcs(
        functions,
        *,
        code = None,
        language = "c",
        compile_defines = None,
        requires = None,
        subst = None):
    """Check multiple functions, creating HAVE_<FUNCTION> defines (AC_CHECK_FUNCS).

    GNU Autoconf's AC_CHECK_FUNCS(function, ...) checks whether each function
    is available (linkable). This macro runs AC_CHECK_FUNC for each function
    and sets HAVE_<FUNCTION> following autoconf conventions.

    Upstream:
    https://www.gnu.org/savannah-checkouts/gnu/autoconf/manual/autoconf-2.72/autoconf.html#index-AC_005fCHECK_002dFUNC

    M4 example (configure.ac):
      AC_CHECK_FUNCS([malloc, free, printf])

    Bazel example:
      load("//autoconf:checks.bzl", "macros")
      macros.AC_CHECK_FUNCS(["malloc", "free", "printf"])
      # Defines: HAVE_MALLOC, HAVE_FREE, HAVE_PRINTF

    Args:
        functions: List of function names to check.
        code: Custom program, or list of programs tried in order, to compile
            and link (applies to all checks); see `AC_CHECK_FUNC`.
        language: Language to use for checks (`"c"` or `"cpp"`).
        compile_defines: Optional list of preprocessor define names (applies to all checks).
        requires: Requirements that must be met (applies to all checks).
        subst: Subst behavior (applies to all checks).

    Returns:
        List of JSON-encoded check strings.
    """
    if not functions:
        return []

    checks = []
    for function in functions:
        define_name = _get_define_name_for_func(function)
        subst_name = subst
        if subst_name == True:
            subst_name = define_name
        check = _ac_check_func(
            function,
            define = define_name,
            code = code,
            language = language,
            compile_defines = compile_defines,
            requires = requires,
            subst = subst_name,
        )
        checks.append(check)

    return checks

def _ac_check_types(
        types,
        *,
        includes = None,
        language = "c",
        compile_defines = None,
        requires = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Check multiple types, creating HAVE_<TYPE> defines (AC_CHECK_TYPES).

    GNU Autoconf's AC_CHECK_TYPE(type, ...) checks whether each type is defined.
    This macro runs AC_CHECK_TYPE for each type and sets HAVE_<TYPE> (e.g.
    HAVE_SIZE_T) following autoconf conventions. Use includes with
    `#include <foo>` for the headers that declare the types.

    Upstream:
    https://www.gnu.org/savannah-checkouts/gnu/autoconf/manual/autoconf-2.72/autoconf.html#index-AC_005fCHECK_002dTYPE

    M4 example (configure.ac):
      AC_CHECK_TYPES([size_t, pthread_t, pid_t], [], [], [[#include <stddef.h>]])
      AC_CHECK_TYPE([pthread_t], [], [], [[#include <pthread.h>]])

    Bazel example (use `#include <foo>` in includes):
      load("//autoconf:checks.bzl", "macros")
      macros.AC_CHECK_TYPES(["size_t", "pthread_t", "pid_t"], includes = ["#include <stddef.h>", "#include <pthread.h>"])
      # Defines: HAVE_SIZE_T, HAVE_PTHREAD_T, HAVE_PID_T

    Args:
        types: List of type names to check.
        includes: Optional list of include directives (e.g. ["#include <stddef.h>"]).
        language: Language to use for checks (`"c"` or `"cpp"`).
        compile_defines: Optional list of preprocessor define names (applies to all checks).
        requires: Requirements that must be met (applies to all checks).
        if_true: Value to use when check succeeds (applies to all checks).
        if_false: Value to use when check fails (applies to all checks).
        subst: Subst behavior (applies to all checks).

    Returns:
        List of JSON-encoded check strings.
    """
    if not types:
        return []

    checks = []
    for type_name in types:
        define_name = _get_define_name_for_type(type_name)
        subst_name = subst
        if subst_name == True:
            subst_name = define_name
        check = _ac_check_type(
            type_name,
            define = define_name,
            includes = includes,
            language = language,
            compile_defines = compile_defines,
            requires = requires,
            if_true = if_true,
            if_false = if_false,
            subst = subst_name,
        )
        checks.append(check)

    return checks

def _ac_check_members(
        aggregate_members,
        *,
        includes = None,
        language = "c",
        compile_defines = None,
        requires = None,
        if_true = None,
        if_false = None,
        subst = None):
    """Check multiple structure members, creating HAVE_<AGG>_<MEMBER> defines (AC_CHECK_MEMBERS).

    GNU Autoconf's AC_CHECK_MEMBER(aggregate.member, ...) checks whether a
    structure member exists. This macro runs AC_CHECK_MEMBER for each
    "aggregate.member" and sets HAVE_<AGGREGATE>_<MEMBER> (e.g.
    HAVE_STRUCT_STAT_ST_RDEV). Use includes with `#include <foo>` for headers
    that declare the aggregate.

    Upstream:
    https://www.gnu.org/savannah-checkouts/gnu/autoconf/manual/autoconf-2.72/autoconf.html#index-AC_005fCHECK_002dMEMBER

    M4 example (configure.ac):
      AC_CHECK_MEMBERS([struct stat.st_rdev, struct tm.tm_zone], [], [], [[#include <sys/stat.h>]])
      AC_CHECK_MEMBER([struct stat.st_rdev], [], [], [[#include <sys/stat.h>]])

    Bazel example (use `#include <foo>` in includes):
      load("//autoconf:checks.bzl", "macros")
      macros.AC_CHECK_MEMBERS(
          ["struct stat.st_rdev", "struct tm.tm_zone"],
          includes = ["#include <sys/stat.h>", "#include <time.h>"],
      )

    Args:
        aggregate_members: List of member specs (e.g. ["struct stat.st_rdev"]).
        includes: Optional list of include directives (e.g. ["#include <sys/stat.h>"]).
        language: Language to use for checks (`"c"` or `"cpp"`).
        compile_defines: Optional list of preprocessor define names (applies to all checks).
        requires: Requirements that must be met (applies to all checks).
        if_true: Value to use when check succeeds (applies to all checks).
        if_false: Value to use when check fails (applies to all checks).
        subst: Subst behavior (applies to all checks).

    Returns:
        List of JSON-encoded check strings.
    """
    if not aggregate_members:
        return []

    checks = []
    for member_spec in aggregate_members:
        # Parse member specification (e.g., "struct stat.st_rdev")
        aggregate, _, member = member_spec.partition(".")

        agg_clean = aggregate.upper().replace(" ", "_").replace(".", "_")
        mem_clean = member.upper().replace(".", "_")
        define = "HAVE_{}_{}".format(agg_clean, mem_clean)

        # AC_CHECK_MEMBER already generates define names automatically, so we don't need to specify it
        check = _ac_check_member(
            member_spec,
            includes = includes,
            language = language,
            compile_defines = compile_defines,
            requires = requires,
            if_true = if_true,
            if_false = if_false,
            subst = subst,
            define = define,
        )
        checks.append(check)

    return checks

def _ac_build_setting(
        *,
        target,
        name,
        define = None,
        subst = None,
        unquote = False):
    """Associate a Bazel build setting target with an autoconf define/subst.

    Reads the value of `target` (any rule providing `BuildSettingInfo`) at
    analysis time and renders it as a pre-computed check result -- the same
    shape `AC_DEFINE` / `AC_SUBST` produce -- so it flows through
    `autoconf_hdr` / `autoconf_srcs` like any other check. No compilation is
    performed.

    The returned value is consumed by the `autoconf` (and `autoconf_cache`)
    macro's `build_settings` parameter, which collects a list of these and
    forwards them to the underlying rule.

    Example:
    ```python
    load("@bazel_skylib//rules:common_settings.bzl", "string_flag")
    load("@rules_cc_autoconf//autoconf:autoconf.bzl", "autoconf")
    load("@rules_cc_autoconf//autoconf:checks.bzl", "checks")

    string_flag(name = "package_name", build_setting_default = "myproj")

    autoconf(
        name = "config",
        build_settings = [
            checks.AC_BUILD_SETTING(
                target = ":package_name",
                name = "ac_cv_package_name",
                define = "PACKAGE_NAME",
                subst = True,
            ),
        ],
    )
    ```

    Args:
        target: Label of a target providing `BuildSettingInfo` (e.g. a
            `string_flag`, `bool_flag`, or `int_flag`).
        name: Cache variable name (e.g. `"ac_cv_package_name"`).
        define: Define name to set in the generated header, or `True` to
            reuse `name`. At least one of `define` or `subst` is required.
        subst: Substitution variable name for `@VAR@` replacement, or `True`
            to reuse `define`/`name`. At least one of `define` or `subst`
            is required.
        unquote: If True, emit the define with AC_DEFINE_UNQUOTED-style
            (trailing space) instead of `/**/`.

    Returns:
        A struct consumed by the `autoconf` / `autoconf_cache` macro's
        `build_settings` parameter.
    """
    if not define and not subst:
        fail("AC_BUILD_SETTING for `{}` must set at least one of `define` or `subst`.".format(target))

    return struct(
        target = target,
        metadata = json.encode({
            "define": define,
            "name": name,
            "subst": subst,
            "unquote": unquote,
        }),
    )

def _ac_lang_program(prologue, body):
    """Build program code from prologue and main body (AC_LANG_PROGRAM).

    GNU Autoconf's AC_LANG_PROGRAM(prologue, body) expands to a complete test
    program: prologue (includes/declarations) followed by main() containing body.
    Use the result as the `code` argument to AC_TRY_COMPILE or AC_TRY_LINK.

    Upstream:
    https://www.gnu.org/savannah-checkouts/gnu/autoconf/manual/autoconf-2.72/autoconf.html#index-AC_005fLANG_005fPROGRAM

    M4 example (configure.ac):
      AC_TRY_COMPILE([AC_LANG_PROGRAM([[#include <stdio.h>]], [printf("test");])], ...)
      AC_TRY_LINK([AC_LANG_PROGRAM([[#include <langinfo.h>]], [char* cs = nl_langinfo(CODESET); return !cs;])], ...)

    Bazel example (use `#include <foo>` in the prologue list):
      load("//autoconf:checks.bzl", "utils", "checks")
      checks.AC_TRY_COMPILE(
          code = utils.AC_LANG_PROGRAM(["#include <stdio.h>"], "printf(\"test\");"),
          define = "HAVE_PRINTF",
      )
      checks.AC_TRY_LINK(
          code = utils.AC_LANG_PROGRAM(
              ["#include <langinfo.h>"],
              "char* cs = nl_langinfo(CODESET); return !cs;",
          ),
          define = "HAVE_LANGINFO_CODESET",
      )

    Args:
        prologue: List of strings (include directives or declarations), joined with newlines.
        body: Code inside main() — a string, or a list of strings joined with newlines.

    Returns:
        A string suitable for the `code` parameter of AC_TRY_COMPILE or AC_TRY_LINK.
    """
    if type(prologue) == type([]):
        prologue_str = "\n".join(prologue)
    else:
        prologue_str = prologue
    if type(body) == type([]):
        body_str = "\n".join(body)
    else:
        body_str = body
    return _AC_LANG_PROGRAM_TEMPLATE.format(prologue_str, body_str)

checks = struct(
    AC_BUILD_SETTING = _ac_build_setting,
    AC_C_RESTRICT = _ac_c_restrict,
    AC_CHECK_ALIGNOF = _ac_check_alignof,
    AC_CHECK_C_COMPILER_FLAG = _ac_check_c_compiler_flag,
    AC_CHECK_CXX_COMPILER_FLAG = _ac_check_cxx_compiler_flag,
    AC_CHECK_DECL = _ac_check_decl,
    AC_CHECK_FUNC = _ac_check_func,
    AC_CHECK_HEADER = _ac_check_header,
    AC_CHECK_LIB = _ac_check_lib,
    AC_CHECK_MEMBER = _ac_check_member,
    AC_CHECK_SIZEOF = _ac_check_sizeof,
    AC_CHECK_TYPE = _ac_check_type,
    AC_COMPUTE_INT = _ac_compute_int,
    AC_DEFINE = _ac_define,
    AC_DEFINE_UNQUOTED = _ac_define_unquoted,
    AC_FAIL = _ac_fail,
    AC_LANG_STANDARD = _ac_lang_standard,
    AC_PROG_CC = _ac_prog_cc,
    AC_PROG_CC_C_O = _ac_prog_cc_c_o,
    AC_PROG_CXX = _ac_prog_cxx,
    AC_SEARCH_LIBS = _ac_search_libs,
    AC_SUBST = _ac_subst,
    AC_TRY_COMPILE = _ac_try_compile,
    AC_TRY_LINK = _ac_try_link,
    AX_CXX_COMPILE_STDCXX = _ax_cxx_compile_stdcxx,
    M4_VARIABLE = _m4_variable,
)

macros = struct(
    AC_CHECK_DECLS = _ac_check_decls,
    AC_CHECK_HEADERS = _ac_check_headers,
    AC_CHECK_FUNCS = _ac_check_funcs,
    AC_CHECK_TYPES = _ac_check_types,
    AC_CHECK_MEMBERS = _ac_check_members,
)

utils = struct(
    AC_LANG_PROGRAM = _ac_lang_program,
    AC_LANG_FUNC_LINK_TRY = _ac_lang_func_link_try,
    AC_INCLUDES_DEFAULT = _AC_INCLUDES_DEFAULT,
)
