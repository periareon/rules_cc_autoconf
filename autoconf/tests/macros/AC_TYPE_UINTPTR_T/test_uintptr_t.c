#include <stdint.h>

#include "autoconf/tests/macros/AC_TYPE_UINTPTR_T/config.h"
#include "autoconf/tests/macros/AC_TYPE_UINTPTR_T/subst.h"

int main(void) {
    int value = 0;
    uintptr_t address = (uintptr_t)&value;
    return address != 0 ? 0 : 1;
}
