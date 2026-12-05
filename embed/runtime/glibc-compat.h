/* The runtime is linked against the toolchain's old glibc stubs, which have no C23 entry points
   (__isoc23_strtol and friends). Keep glibc >= 2.38 headers from redirecting to them. */
#include <features.h>
#undef __GLIBC_USE_C2X_STRTOL
#define __GLIBC_USE_C2X_STRTOL 0
