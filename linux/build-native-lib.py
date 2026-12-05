#!/usr/bin/env python3
"""Builds the native library of a Lake workspace's packages for leanfastd (docs/native-libs.md).

usage: build-native-lib.py [options] --out DIR WORKSPACE [ROOT_MODULE...]

Takes the C that Lake keeps for every module (`.lake/build/ir/**/*.c`, in the workspace and in
`.lake/packages/*`), checks that it belongs to the `.olean` files next to it (Lake's `.trace`, else its
`.hash` files), compiles it with the toolchain's compiler and links ONE shared library:

  DIR/liblfnative.so   loaded by the server with LEANFAST_NATIVE_LIBS=DIR
  DIR/manifest.json    toolchain commit, library size and hash, and per module the files it was built
                       with (path, size, hash): the server refuses the library when one of them differs
  DIR/report.txt       the modules left out, with the reason, the symbols that two modules define,
                       and the `extern` declarations found

Without ROOT_MODULE every module that has C is taken; with roots, their import closure. Left out:
modules with a `main` function, modules matching --exclude, the modules of Mathlib's cache executable
(`Cache`, `Cache.*`), and, found from the compiled objects, every module that refers to a symbol that
neither the server (Init/Std/Lean and the runtime) nor a module that stays defines. That is how code
that needs Lake goes (Lake is not in the server, and stock Lean interprets it too), and with it only
the modules that really call it, not everything that imports them: a module left out is interpreted,
as without the library, and the modules that import it stay.

Two modules of one package that declare the same name define the same symbol, and one library can hold
one of them. The module that more modules depend on stays; the other goes, with the modules that use
it. Every such symbol is printed, with both modules, here and in report.txt. A module that is not in
the library and defines a symbol that the library has from another module is listed in the manifest
(`shadowed`): a check that imports it runs interpreted, because by name alone its declaration would
run the other module's code.

When a module of the --require list is left out, no library is written and the exit code is 3: without
the tactic front ends the library gives little, and a check run with it measures nothing.

The C is changed in one place before compiling: in each module's initializer the calls of `[init]`
declarations are removed and the initializer is renamed (`lfk_initialize_…`), so that Lean does not find
it: `[init]` declarations run in the interpreter, as without the library, and what is left assigns the
module's constants (`Leanfast.Native.ensureConstants`). The initializer of a module that is left out
becomes an empty function. THE LIBRARY IS THEREFORE NOT FOR STOCK `lean --load-dynlib`: nothing would
assign its constants there.

options:
  --toolchain DIR     Lean toolchain (default: `lean --print-prefix`)
  --jobs N            parallel compilations (default: number of processors)
  --cflags "..."      extra compiler flags, for example "-march=native"
  --package DIR       a package directory outside WORKSPACE/.lake/packages (repeatable)
  --exclude GLOB      leave out modules matching the pattern (repeatable), for example 'MyProject*'
  --no-default-exclude  do not leave out `Cache` and `Cache.*`
  --require MODULE    a module that must be in the library (repeatable); by default those of
                      Mathlib.Tactic.Core, Mathlib.Tactic.Linarith.Frontend, Mathlib.Tactic.Ring.Basic,
                      Mathlib.Tactic.NormNum.Core, Mathlib.Tactic.Positivity.Core and Aesop.Main that
                      are among the selected modules
  --no-require        build whatever is left
  --allow-unverified  build also when the C of a module cannot be tied to its .olean (no trace, no
                      .hash file); a mismatch is always an error
  --estimate          stop after selection and verification: print module count and bytes of C
"""
import argparse, concurrent.futures, fnmatch, hashlib, json, os, re, struct, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
CORE = ("Init", "Std", "Lean")
INIT_DEF = re.compile(r"^LEAN_EXPORT lean_object\* ((?:runtime_|meta_)?initialize_\w+)\(uint8_t builtin\) \{$", re.M)
INIT_ID = re.compile(r"\b((?:runtime_|meta_)?initialize_\w+)\b")
INIT_REGION = re.compile(r"^(?:lean_object\* (?:runtime_|meta_)?initialize_\w+\(uint8_t builtin\);|static bool _G_\w*initialized = false;)$", re.M)
ACTION = re.compile(r"res = \w+\(\);")
FUN_DEF = re.compile(r"^[^\n(;=]*?\b(\w+)\([^\n;]*\)\{$", re.M)
MAIN = re.compile(r"^int main\(int argc, char \*\* ?argv\)", re.M)
# symbols of Lean code and of the runtime: what the server or the library has to define
LEAN_SYM = re.compile(r"(?:l_|lp_|lean_|_init_|lfk_|(?:runtime_|meta_)?initialize_)")
# the server's hook for library code that reads the heartbeat count (lean/nativehook.c)
HOOKS = {"lf_native_hb_read"}
# global definitions in a module's C: the symbols of a module that is not compiled
C_DEF = re.compile(r"^LEAN_EXPORT [^\n(;=]*?\b(\w+)(?:\([^\n;]*\) ?\{$|;$| = )", re.M)
# Mathlib's cache executable: its modules declare again what Mathlib modules declare, and no check imports them
DEFAULT_EXCLUDE = ("Cache", "Cache.*")
REQUIRED = ("Mathlib.Tactic.Core", "Mathlib.Tactic.Linarith.Frontend", "Mathlib.Tactic.Ring.Basic",
            "Mathlib.Tactic.NormNum.Core", "Mathlib.Tactic.Positivity.Core", "Aesop.Main")
SCRIPT_VERSION = "3"


def elf_symbols(path, dynamic=False):
    """(defined, undefined) global symbols of a 64-bit little-endian ELF object or shared library."""
    with open(path, "rb") as f:
        data = f.read()
    if data[:6] != b"\x7fELF\x02\x01":
        die(f"{path}: not a 64-bit little-endian ELF file")
    shoff, = struct.unpack_from("<Q", data, 0x28)
    shentsize, shnum = struct.unpack_from("<HH", data, 0x3A)
    want = 11 if dynamic else 2                             # SHT_DYNSYM, SHT_SYMTAB
    defined, undefined = set(), set()
    for i in range(shnum):
        _, typ, _, _, off, size, link, _, _, entsize = struct.unpack_from("<IIQQQQIIQQ", data, shoff + i * shentsize)
        if typ != want or entsize != 24:
            continue
        _, _, _, _, stroff, strsize, _, _, _, _ = struct.unpack_from("<IIQQQQIIQQ", data, shoff + link * shentsize)
        strs = data[stroff:stroff + strsize]
        for name, info, _, shndx, _, _ in struct.iter_unpack("<IBBHQQ", data[off:off + size]):
            if info >> 4 == 0 or not name:                  # local
                continue
            sym = strs[name:strs.index(b"\0", name)].decode("ascii", "replace")
            (undefined if shndx == 0 else defined).add(sym)
    return defined, undefined


def digest(names):
    return hashlib.sha1("\n".join(sorted(set(names))).encode()).digest()


def die(msg):
    print("build-native-lib: " + msg, file=sys.stderr)
    sys.exit(1)


def find_modules(ws, extra):
    """{module: (c file, lib dir of its package)}"""
    pkgs = [ws] + extra
    pd = os.path.join(ws, ".lake", "packages")
    if os.path.isdir(pd):
        pkgs += sorted(os.path.join(pd, d) for d in os.listdir(pd))
    mods = {}
    for pkg in pkgs:
        ir = os.path.join(pkg, ".lake", "build", "ir")
        if not os.path.isdir(ir):
            continue
        lib = os.path.join(pkg, ".lake", "build", "lib", "lean")
        for d, _, files in os.walk(ir):
            for f in files:
                if not f.endswith(".c"):
                    continue
                path = os.path.join(d, f)
                name = os.path.relpath(path, ir)[:-2].replace(os.sep, ".")
                if name in mods:
                    die(f"module {name} has C in two packages: {mods[name][0]} and {path}")
                mods[name] = (path, lib)
    return mods


def header(path):
    """(imports, has main) from the two comment lines Lean writes at the top of a module's C."""
    with open(path, "rb") as f:
        head = f.read(1 << 16).decode("utf-8", "replace")
        m = re.search(r"^// Imports:(.*)$", head, re.M)
        while m is None or m.end() == len(head):          # a very long import list
            more = f.read(1 << 20).decode("utf-8", "replace")
            if not more:
                break
            head += more
            m = re.search(r"^// Imports:(.*)$", head, re.M)
    if m is None:
        die(f"{path}: not Lean compiler output")
    words = [w for w in m.group(1).split() if w not in ("import", "public", "private", "meta", "all")]
    return sorted(set(words))


def transform(text, server_syms):
    """The module's C with `[init]` calls removed from its initializers, and every module initializer
    that the server does not define renamed (its own and those of the modules it imports)."""
    m = INIT_REGION.search(text)
    if m is None:
        die("no module initializer found")
    head, tail = text[:m.start()], text[m.start():]
    out, lines, i = [], tail.split("\n"), 0
    while i < len(lines):
        if ACTION.fullmatch(lines[i]):
            # res = f(); if (error) return res; [decl = value(res); [mark persistent;]] lean_dec_ref(res);
            j = i + 1
            while lines[j] != "lean_dec_ref(res);":
                j += 1
            i = j + 1
            continue
        out.append(lines[i])
        i += 1
    tail = "\n".join(out)
    if "lean_io_result_get_value(res)" in tail:
        die("an [init] call is left in a module initializer")
    tail = INIT_ID.sub(lambda m: m.group(1) if m.group(1) in server_syms else "lfk_" + m.group(1), tail)
    return head + tail


def main():
    ap = argparse.ArgumentParser(usage=__doc__)
    ap.add_argument("--out", required=True)
    ap.add_argument("--toolchain")
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 2)
    ap.add_argument("--cflags", default="")
    ap.add_argument("--exclude", action="append", default=[])
    ap.add_argument("--no-default-exclude", action="store_true")
    ap.add_argument("--require", action="append", default=[])
    ap.add_argument("--no-require", action="store_true")
    ap.add_argument("--package", action="append", default=[])
    ap.add_argument("--allow-unverified", action="store_true")
    ap.add_argument("--estimate", action="store_true")
    ap.add_argument("workspace")
    ap.add_argument("roots", nargs="*")
    a = ap.parse_args()
    ws = os.path.realpath(a.workspace)
    tc = a.toolchain or subprocess.check_output(["lean", "--print-prefix"], cwd=ws, text=True).strip()
    lean, leanc, clang = (os.path.join(tc, "bin", x) for x in ("lean", "leanc", "clang"))
    githash = subprocess.check_output([lean, "--githash"], text=True).strip()
    out = os.path.realpath(a.out)
    os.makedirs(os.path.join(out, "obj"), exist_ok=True)
    t0 = time.time()

    mods = find_modules(ws, [os.path.realpath(p) for p in a.package])
    if not mods:
        die(f"no C files under {ws}/.lake (build/ir)")
    imports = {}
    with concurrent.futures.ThreadPoolExecutor(8) as ex:
        for name, imps in zip(mods, ex.map(lambda n: header(mods[n][0]), list(mods))):
            imports[name] = imps
    # selection
    if a.roots:
        missing = [r for r in a.roots if r not in mods]
        if missing:
            die("no C for root modules: " + " ".join(missing))
        sel, todo = set(), list(a.roots)
        while todo:
            n = todo.pop()
            if n in sel:
                continue
            sel.add(n)
            todo += [i for i in imports[n] if i in mods]
    else:
        sel = set(mods)
    absent = [r for r in a.require if r not in sel]
    if absent:
        die("--require: not among the selected modules: " + " ".join(absent))
    required = [] if a.no_require else [r for r in REQUIRED if r in sel] + a.require
    left = {}
    for n in sel:
        if any(fnmatch.fnmatchcase(n, g) for g in a.exclude):
            left[n] = "excluded by --exclude"
            continue
        if not a.no_default_exclude and any(fnmatch.fnmatchcase(n, g) for g in DEFAULT_EXCLUDE):
            left[n] = "excluded by default: a module of Mathlib's cache executable (--no-default-exclude)"
            continue
        with open(mods[n][0], "rb") as f:
            f.seek(max(0, os.path.getsize(mods[n][0]) - (1 << 16)))
            if MAIN.search(f.read().decode("utf-8", "replace")):
                left[n] = "has a main function"
    sel = sorted(sel - set(left))
    # import order: a module after everything it imports
    order, seen = [], set()
    for root in sel:
        stack = [(root, iter(imports[root]))]
        if root in seen:
            continue
        seen.add(root)
        while stack:
            n, it = stack[-1]
            nxt = next((i for i in it if i in mods and i not in seen), None)
            if nxt is None:
                order.append(n)
                stack.pop()
            else:
                seen.add(nxt)
                stack.append((nxt, iter(imports[nxt])))
    selset = set(sel)
    sel = [n for n in order if n in selset]
    c_bytes = sum(os.path.getsize(mods[n][0]) for n in sel)
    print(f"{len(sel)} modules to compile, {c_bytes / 1e6:.0f} MB of C; {len(left)} left out so far", flush=True)
    if not sel:
        die("nothing to build")

    # the files of each module, and their hashes
    files = {}
    for n in sel:
        base = os.path.join(mods[n][1], *n.split("."))
        fs = [base + e for e in (".olean", ".olean.server", ".olean.private", ".ir", ".ir.sig") if os.path.exists(base + e)]
        if not fs or not fs[0].endswith(".olean"):
            die(f"module {n}: no {base}.olean")
        files[n] = fs
    req = []
    for n in sel:
        req.append("t " + mods[n][0])
        req += ["b " + p for p in files[n]]
    p = subprocess.run([lean, "--run", os.path.join(HERE, "native-lib-hash.lean")], input="\n".join(req) + "\n",
                       capture_output=True, text=True)
    lines = p.stdout.split("\n")
    if p.returncode != 0 or len(lines) < len(req):
        die("the hash helper failed: " + p.stderr[-2000:])
    hashes = {r[2:]: tuple(l.split()) for r, l in zip(req, lines)}
    unverified = []
    for n in sel:
        c = mods[n][0]
        base = os.path.join(mods[n][1], *n.split("."))
        want = {}
        if os.path.exists(base + ".trace"):
            try:
                o = json.load(open(base + ".trace")).get("outputs") or {}
            except ValueError:
                o = {}
            if isinstance(o.get("c"), str):
                want[c] = o["c"].split(".")[0]
            ol = o.get("o")
            for x in ([ol] if isinstance(ol, str) else ol or []):
                want[base + x[x.index("."):]] = x.split(".")[0]
            if isinstance(o.get("r"), str):
                want[base + ".ir"] = o["r"].split(".")[0]
        for path in [c] + files[n]:
            if path not in want and os.path.exists(path + ".hash"):
                want[path] = open(path + ".hash").read().strip()
        for path, h in want.items():
            if path in hashes and hashes[path][0] != h:
                die(f"module {n}: {path} is not the file Lake built (hash {hashes[path][0]}, recorded {h}); "
                    "rebuild the workspace or fetch its cache again")
        if c not in want or files[n][0] not in want:
            unverified.append(n)
    if unverified:
        msg = f"{len(unverified)} modules have no Lake trace or .hash file tying their C to their .olean (first: {unverified[0]})"
        if not a.allow_unverified:
            die(msg + "; --allow-unverified builds anyway")
        print("warning: " + msg, flush=True)
    if a.estimate:
        return

    # initializer symbols, compile
    # library code that reads the heartbeat count does it through the server (lean/nativehook.c)
    cflags = ["-O3", "-DNDEBUG", "-DLEAN_EXPORTING", "-fPIC", "-Dlean_io_get_num_heartbeats=lf_native_hb_read"] + a.cflags.split()
    stamp_key = SCRIPT_VERSION + " " + githash + " " + " ".join(cflags)
    # what the server defines: the toolchain's shared libraries export the same Lean symbols
    server_syms = set(HOOKS)
    for so in ("libleanshared.so", "libleanshared_1.so", "libleanshared_2.so", "libInit_shared.so"):
        if os.path.exists(os.path.join(tc, "lib", "lean", so)):
            server_syms |= elf_symbols(os.path.join(tc, "lib", "lean", so), dynamic=True)[0]
    if "lean_mk_string" not in server_syms or "initialize_Init" not in server_syms:
        die(f"no Lean runtime symbols found in the shared libraries of {tc}/lib/lean")
    texts = {}
    inits = {}

    def scan(n):
        text = open(mods[n][0], encoding="utf-8").read()
        syms = INIT_DEF.findall(text)
        main_init = [s for s in syms if s.startswith("initialize_")]
        if len(main_init) != 1:
            die(f"module {n}: expected one initializer, found {syms}")
        defs = set(FUN_DEF.findall(text))
        ext = sorted(d for d in defs if d.endswith("___boxed") and d[:-8] not in defs)
        return n, syms, main_init[0], ext, digest(C_DEF.findall(text))

    with concurrent.futures.ThreadPoolExecutor(8) as ex:
        scanned = list(ex.map(scan, sel))
    externs, c_defs = {}, {}
    for n, syms, main_init, ext, cd in scanned:
        if main_init in server_syms:
            die(f"module {n}: the server already defines {main_init}")
        inits[n] = "lfk_" + main_init
        externs[n], c_defs[n] = ext, cd

    def compile_one(n):
        obj = os.path.join(out, "obj", *n.split(".")) + ".o"
        stamp = obj + ".stamp"
        want = stamp_key + " " + hashes[mods[n][0]][0]
        if os.path.exists(obj) and os.path.exists(stamp) and os.path.exists(obj + ".syms") and open(stamp).read() == want:
            return obj, 0.0
        os.makedirs(os.path.dirname(obj), exist_ok=True)
        t = time.time()
        src = transform(open(mods[n][0], encoding="utf-8").read(), server_syms)
        p = subprocess.run([leanc, "-c", "-x", "c", "-", "-o", obj + ".tmp"] + cflags, input=src.encode("utf-8"),
                           capture_output=True)
        if p.returncode != 0:
            die(f"module {n}: compiler failed:\n" + p.stderr.decode("utf-8", "replace")[-4000:])
        os.replace(obj + ".tmp", obj)
        d, u = elf_symbols(obj)
        json.dump([sorted(d), sorted(x for x in u if LEAN_SYM.match(x) and x not in server_syms)], open(obj + ".syms", "w"))
        open(stamp, "w").write(want)
        return obj, time.time() - t

    objs, done, cpu = {}, 0, 0.0
    with concurrent.futures.ThreadPoolExecutor(a.jobs) as ex:
        for n, (obj, secs) in zip(sel, ex.map(compile_one, sel)):
            objs[n] = obj
            done += 1
            cpu += secs
            if done % 200 == 0 or done == len(sel):
                print(f"compiled {done}/{len(sel)} ({time.time() - t0:.0f} s)", flush=True)

    # Which modules can stay: every Lean symbol a module refers to must be defined by the server or by a
    # module that stays. Module initializers are left aside: one that nothing defines gets an empty body.
    defs, refs, definers, misread = {}, {}, {}, []
    for n in sel:
        d, u = json.load(open(objs[n] + ".syms"))
        defs[n], refs[n] = d, [x for x in u if not INIT_ID.fullmatch(x[4:] if x.startswith("lfk_") else x)]
        if digest(x[4:] if x.startswith("lfk_") else x for x in d) != c_defs[n]:
            misread.append(n)
        for x in d:
            definers.setdefault(x, []).append(n)
    twice = {x: ms for x, ms in definers.items() if len(ms) > 1}
    # A symbol that several modules define: a module that refers to it means the definer it imports.
    rev, importers = {}, {}
    for n in mods if twice else ():
        for i in imports[n]:
            rev.setdefault(i, []).append(n)
    for m in {m for ms in twice.values() for m in ms}:
        importers[m], todo = set(), [m]
        while todo:
            for n in rev.get(todo.pop(), ()):
                if n not in importers[m]:
                    importers[m].add(n)
                    todo.append(n)
    users, missing, because = {}, [], {}
    for n in sel:
        for x in refs[n]:
            ms = definers.get(x)
            if ms is None:
                missing.append((n, x))
                continue
            if len(ms) > 1:
                ms = [m for m in ms if n in importers[m]] or ms
            for m in ms:
                users.setdefault(m, []).append((n, x))

    def leave_out(m, why):
        left[m], todo = why, [m]
        while todo:
            m = todo.pop()
            for n, x in users.get(m, ()):
                if n not in left:
                    left[n], because[n] = f"refers to {x} of {m}, which is left out", m
                    todo.append(n)

    def dependents(m):
        seen, todo = {m}, [m]
        while todo:
            for n, _ in users.get(todo.pop(), ()):
                if n not in seen and n not in left:
                    seen.add(n)
                    todo.append(n)
        return len(seen) - 1

    for n, x in missing:
        if n not in left:
            leave_out(n, f"refers to {x}, which neither the server nor the library defines")
    # Of the modules that define the same symbol one stays: the one more modules depend on.
    rivals = {}
    for x, ms in sorted(twice.items()):
        for m in ms:
            for o in ms:
                if o != m:
                    rivals.setdefault(m, {}).setdefault(o, x)
    weight = {m: dependents(m) for m in rivals if m not in left}
    stay = []
    for m in sorted(weight, key=lambda m: (-weight[m], m)):
        if m in left:
            continue
        w = next((w for w in stay if w in rivals[m] and w not in left), None)
        if w is None:
            stay.append(m)
        else:
            leave_out(m, f"defines {rivals[m][w]}, which {w} defines too; {w} stays: {weight[w]} modules "
                         f"depend on it, {weight[m]} on this one")
    notes = []
    for m in sorted(rivals):
        for o, x in sorted(rivals[m].items()):
            if m < o:
                more = sum(1 for ms in twice.values() if m in ms and o in ms) - 1
                notes.append(f"duplicate: {x}{f' and {more} more' if more else ''}: defined by "
                             + " and by ".join(f"{q} ({'left out' if q in left else 'stays'})" for q in (m, o)))
    sel = [n for n in sel if n not in left]
    if not sel:
        die("nothing to build")
    have = {}
    for n in sel:
        have.update((x, n) for x in defs[n])
    stubs = sorted({x for n in sel for x in json.load(open(objs[n] + ".syms"))[1]
                    if x.startswith("lfk_") and x not in have})
    stub_c = os.path.join(out, "obj", "lfk_stubs.c")
    with open(stub_c, "w") as f:
        f.write("#include <lean/lean.h>\n")
        for x in stubs:
            f.write(f"LEAN_EXPORT lean_object* {x}(uint8_t builtin) {{ return lean_io_result_mk_ok(lean_box(0)); }}\n")
    subprocess.check_call([leanc, "-c", stub_c, "-o", stub_c[:-2] + ".o"] + cflags)

    # A module outside the library that defines a symbol of the library: its declaration is not the one
    # the library's code was compiled from.
    def shadows(n):
        d = defs[n] if n in defs else C_DEF.findall(open(mods[n][0], encoding="utf-8").read())
        x = next((x for x in d if x in have), None)
        return None if x is None else (n, x)

    with concurrent.futures.ThreadPoolExecutor(8) as ex:
        shadowed = dict(filter(None, ex.map(shadows, sorted(set(mods) - set(sel)))))
    for n, x in sorted(shadowed.items()):
        notes.append(f"shadowed: {n}: defines {x}, which {have[x]} defines too: a check that imports {n} runs interpreted")
    if misread:
        notes.append(f"warning: for {len(misread)} modules the definitions read from the C are not those of the object "
                     f"(first: {misread[0]}): a module that is not compiled may be missing from the shadowed list")
    lost = [r for r in required if r not in set(sel)]
    for r in lost:
        chain, m = [r], r
        while m in because:
            m = because[m]
            chain.append(m)
        notes.append(f"REQUIRED MODULE LEFT OUT: {r}: " + (f"through {' <- '.join(chain[1:])}: " if chain[1:] else "") + left[m])
    n_ext = sum(len(externs[n]) for n in sel)
    with open(os.path.join(out, "report.txt"), "w") as f:
        f.write(f"{len(sel)} modules taken, {len(left)} left out\n")
        for n in sorted(left):
            f.write(f"left out: {n}: {left[n]}\n")
        for line in notes:
            f.write(line + "\n")
        f.write(f"{n_ext} extern declarations (a wrapper without the function it wraps)\n")
        for n in sel:
            for e in externs[n]:
                f.write(f"extern: {n}: {e}\n")
    print(f"{len(sel)} modules taken, {len(left)} left out (report.txt)", flush=True)
    for line in notes:
        print("build-native-lib: " + line, file=sys.stderr, flush=True)
    if lost:
        # a library that an earlier run left in DIR must not pass for this one
        if os.path.exists(os.path.join(out, "manifest.json")):
            os.remove(os.path.join(out, "manifest.json"))
        print(f"build-native-lib: NO LIBRARY WRITTEN: {len(lost)} required modules are left out (report.txt); "
              "--no-require builds without them", file=sys.stderr)
        sys.exit(3)
    if n_ext:
        print(f"{n_ext} extern declarations in the library (report.txt): stock cannot call them from "
              "interpreted code; library code that calls them answers where stock fails", flush=True)

    # link: one library, references among its own symbols bound at link time, everything else (the Lean
    # runtime and Init/Std/Lean, in the server) at load time; no dependency on any Lean shared library
    lib = os.path.join(out, "liblfnative.so")
    rsp = os.path.join(out, "objects.rsp")
    open(rsp, "w").write("\n".join([objs[n] for n in sel] + [stub_c[:-2] + ".o"]) + "\n")
    t = time.time()
    subprocess.check_call([clang, "-shared", "-nostdlib", "-fuse-ld=lld", "-B" + os.path.join(tc, "bin"),
                           "-Wl,-Bsymbolic", "-Wl,-z,now", "-Wl,--build-id=none", "-o", lib + ".tmp", "@" + rsp])
    os.replace(lib + ".tmp", lib)
    link_secs = time.time() - t
    p = subprocess.run([lean, "--run", os.path.join(HERE, "native-lib-hash.lean")], input="b " + lib + "\n",
                       capture_output=True, text=True, check=True)
    manifest = {
        "version": 3, "toolchain": githash, "lib": "liblfnative.so", "libSize": os.path.getsize(lib),
        "libHash": p.stdout.split()[1], "cflags": " ".join(cflags), "workspace": ws,
        "modules": [{"name": n, "init": inits[n],
                     "files": [{"path": f, "size": os.path.getsize(f), "hash": hashes[f][1]} for f in files[n]]}
                    for n in sel],
        "shadowed": sorted(shadowed),
    }
    tmp = os.path.join(out, "manifest.json.tmp")
    json.dump(manifest, open(tmp, "w"))
    os.replace(tmp, os.path.join(out, "manifest.json"))
    print(f"{lib}: {os.path.getsize(lib) / 1e6:.0f} MB, {len(sel)} modules; compile {cpu:.0f} CPU s, link {link_secs:.0f} s, "
          f"total {time.time() - t0:.0f} s wall", flush=True)
    print(f"server: LEANFAST_NATIVE_LIBS={out}", flush=True)


if __name__ == "__main__":
    main()
