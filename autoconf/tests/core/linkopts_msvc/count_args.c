/* windows.h must precede shellapi.h */
/* clang-format off */
#include <windows.h>
#include <shellapi.h>
/* clang-format on */

int count_args(void) {
    int argc = 0;
    LPWSTR* argv = CommandLineToArgvW(L"probe.exe one two", &argc);
    LocalFree(argv);
    return argc;
}
