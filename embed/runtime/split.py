#!/usr/bin/env python3
"""Splits a runtime archive the way embed/build.rs does for LF_STATIC_LEAN=1 (`split_runtime`), for
programs linked with leanc (stress/run.sh, test/run.sh):
  split.py LLVM_AR ARCHIVE STOCK_LIBLEANRT OUTDIR
Prints the link arguments. An archive whose members are all stock-named: the members that differ
from stock, as objects (linked ahead of the toolchain's libleanrt.a, which supplies the rest).
Otherwise: OUTDIR/whole.a (stock-named members and, outside a Rust sysroot, members with an
.init_array constructor) inside --whole-archive, then OUTDIR/plain.a (the rest) as a plain archive."""
import os, struct, subprocess, sys

CRATES = {"std", "core", "alloc", "compiler_builtins", "panic_abort", "panic_unwind", "unwind", "std_detect",
          "rustc_std_workspace_core", "rustc_std_workspace_alloc", "rustc_std_workspace_std", "hashbrown",
          "addr2line", "gimli", "object", "miniz_oxide", "adler2", "memchr", "cfg_if", "rustc_demangle", "libc"}


def rust_sysroot_member(n):
    if "-" not in n:
        return False
    k, rest = n.split("-", 1)
    if k in CRATES and ".rcgu.o" in rest:
        return True
    return len(k) == 16 and all(c in "0123456789abcdefABCDEF" for c in k) and ".rcgu." not in rest


def has_init_array(path):
    b = open(path, "rb").read()
    if len(b) < 64 or b[:4] != b"\x7fELF" or b[4] != 2 or b[5] != 1:
        return False
    shoff, = struct.unpack_from("<Q", b, 0x28)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", b, 0x3a)
    if shoff == 0 or shstrndx >= shnum:
        return False
    stroff, = struct.unpack_from("<Q", b, shoff + shstrndx * shentsize + 0x18)
    for i in range(shnum):
        name_off, = struct.unpack_from("<I", b, shoff + i * shentsize)
        end = b.index(b"\0", stroff + name_off)
        name = b[stroff + name_off:end].decode("latin-1")
        if name == ".init_array" or name.startswith(".init_array."):
            return True
    return False


def main():
    ar, archive, stock, out = sys.argv[1:5]
    lst = lambda a: subprocess.run([ar, "t", a], check=True, capture_output=True, text=True).stdout.split()
    names, stock_names = lst(archive), set(lst(stock))
    assert len(set(names)) == len(names), f"{archive}: a member name occurs twice; cannot split by name"
    x, sx = os.path.join(out, "x"), os.path.join(out, "stock")
    os.makedirs(x); os.makedirs(sx)
    subprocess.run([ar, "x", os.path.abspath(archive)], cwd=x, check=True)
    if all(n in stock_names for n in names):
        subprocess.run([ar, "x", os.path.abspath(stock)], cwd=sx, check=True)
        same = lambda n: open(os.path.join(x, n), "rb").read() == open(os.path.join(sx, n), "rb").read()
        print(" ".join(os.path.join(x, n) for n in names if not same(n)))
        return
    whole = [n for n in names if n in stock_names or (not rust_sysroot_member(n) and has_init_array(os.path.join(x, n)))]
    plain = [n for n in names if n not in set(whole)]
    for name, members in (("whole.a", whole), ("plain.a", plain)):
        subprocess.run([ar, "rcs", os.path.join(out, name)] + members, cwd=x, check=True)
    print(f"-Wl,--whole-archive {out}/whole.a -Wl,--no-whole-archive {out}/plain.a")
    print(f"split: {len(whole)} whole, {len(plain)} plain", file=sys.stderr)


main()
