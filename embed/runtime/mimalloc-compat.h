/* Force-included when static.c (mimalloc) is compiled: the toolchain's static.c.o was built against
   kernel headers without PR_SET_VMA, so its mmap does not name the mapping; keep it that way. */
#include <sys/prctl.h>
#undef PR_SET_VMA
