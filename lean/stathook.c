/* What a file's size and modification time do not say: its inode, device and status-change time
   (Leanfast/Engine.lean `stampOf`). A rebuild that keeps size and mtime (`touch -r`, `cp -p`, `rsync -t`,
   tar) still gets a new ctime, which no user call can set back, and a file replaced by a rename a new inode.
   Linux: statx(2), whose layout is the same on every architecture; macOS arm64: stat(2) with the 64-bit
   inode layout. Elsewhere "" (the stamp is then size and mtime only).
   The toolchain's compiler ships without libc headers, hence the prototypes. */
#include <lean/lean.h>
#include <stdint.h>

extern int snprintf(char *, unsigned long, const char *, ...);

#if defined(__linux__) && (defined(__x86_64__) || defined(__aarch64__))
extern long syscall(long, ...);
#if defined(__x86_64__)
#define LF_SYS_STATX 332
#else
#define LF_SYS_STATX 291
#endif
static int file_id(const char *path, char *out, unsigned long n) {
    _Alignas(8) unsigned char b[256];
    for (int i = 0; i < 256; i++) b[i] = 0;
    /* AT_FDCWD, flags 0 (follow links), STATX_BASIC_STATS */
    if (syscall(LF_SYS_STATX, -100, path, 0, 0x7ffu, b) != 0) return 0;
    uint64_t ino = *(uint64_t *)(b + 32);
    int64_t csec = *(int64_t *)(b + 96);
    uint32_t cnsec = *(uint32_t *)(b + 104);
    uint32_t dmaj = *(uint32_t *)(b + 136), dmin = *(uint32_t *)(b + 140);
    snprintf(out, n, "%llu:%u.%u:%lld.%u", (unsigned long long)ino, dmaj, dmin, (long long)csec, cnsec);
    return 1;
}
#elif defined(__APPLE__) && defined(__aarch64__)
extern int stat(const char *, void *);
static int file_id(const char *path, char *out, unsigned long n) {
    _Alignas(8) unsigned char b[144];
    if (stat(path, b) != 0) return 0;
    int32_t dev = *(int32_t *)(b + 0);
    uint64_t ino = *(uint64_t *)(b + 8);
    int64_t csec = *(int64_t *)(b + 64);
    int64_t cnsec = *(int64_t *)(b + 72);
    snprintf(out, n, "%llu:%d:%lld.%lld", (unsigned long long)ino, dev, (long long)csec, (long long)cnsec);
    return 1;
}
#else
static int file_id(const char *path, char *out, unsigned long n) { (void)path; (void)out; (void)n; return 0; }
#endif

/* `BaseIO String`: no world argument, the value itself (this toolchain's calling convention) */
LEAN_EXPORT lean_obj_res lf_file_id(b_lean_obj_arg path) {
    char buf[96];
    if (!file_id(lean_string_cstr(path), buf, sizeof buf)) buf[0] = 0;
    return lean_mk_string(buf);
}
