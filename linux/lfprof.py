#!/usr/bin/env python3
"""Reads one dump of leanfastd's profiler (`leanfastd profile --out DIR`) and prints where the CPU went;
or one stack dump (`leanfastd stacks --out DIR`, or STORE/stalls/* after a stall) and prints every
thread's stack, threads with the same stack together.

    lfprof.py DIR [--top 30] [--threads 12] [--hot 5] [--seconds] [--no-disasm] [--frames 24]

Needs python3 and, for names and disassembly, binutils (`nm`, `objdump`): without `nm` the symbol tables
are read here (names stay mangled), without `objdump` the disassembly is left out. The binaries and
libraries named in DIR/maps.txt must still be the ones the server ran.

Each sample is one SIGPROF after 1/HZ s of one thread's CPU time (of wall-clock time when the server
ran with LEANFAST_PROF=HZ,RECORDS,wall), weighted by the timer's overrun. Its
"self" place is the interrupted pc: the instruction about to run, so the cost of a slow instruction
(a `lock`-prefixed one, a load that missed) usually shows on the one after it. Its stack is the pc plus
the words of the first 4 KiB of the stack that point just behind a call instruction; these are return
addresses of live frames or old ones left in the frame, so "inclusive" is an estimate (a function is
counted once per sample). A name with "~" comes from a library with dynamic symbols only (libc, for one):
it is the nearest exported symbol below the address, which for an internal function is a wrong name.
"""
import argparse, bisect, collections, json, os, shutil, struct, subprocess, sys
from array import array

REC_MAGIC = int.from_bytes(b"LFPROF01", "little")


def read_samples(d):
    raw = open(os.path.join(d, "samples.bin"), "rb").read()
    magic, rec, n, hz, dropped, start, end, pid = struct.unpack_from("<8Q", raw, 0)
    if magic != REC_MAGIC: sys.exit(f"{d}/samples.bin: not a profiler dump")
    w = array("Q"); w.frombytes(raw[64:64 + n * rec * 8])
    if sys.byteorder != "little": w.byteswap()
    out = []
    for i in range(n):
        b = i * rec
        head = w[b]
        if not head: continue
        tid, ncand, flags, weight = head & 0xffffffff, (head >> 32) & 0xff, (head >> 40) & 0xff, head >> 48
        out.append((tid, w[b + 1], weight, w[b + 2], list(w[b + 4:b + 4 + ncand])))
    return dict(hz=hz, dropped=dropped, start=start, end=end, pid=pid), out


class Elf:
    """PT_LOAD segments and function symbols of one ELF file."""

    def __init__(self, path):
        self.path = path; self.loads = []; self.syms = []; self.names = []; self.f = None; self.dynamic_only = False
        try:
            self.f = open(path, "rb"); h = self.f.read(64)
        except OSError:
            return
        if h[:4] != b"\x7fELF" or h[4] != 2: return
        phoff, shoff = struct.unpack_from("<QQ", h, 32)
        phentsize, phnum, shentsize, shnum = struct.unpack_from("<HHHH", h, 54)
        self.f.seek(phoff); ph = self.f.read(phentsize * phnum)
        for i in range(phnum):
            t, _, off, vaddr, _, filesz, _, _ = struct.unpack_from("<IIQQQQQQ", ph, i * phentsize)
            if t == 1: self.loads.append((off, vaddr, filesz))
        self.load_symbols(shoff, shentsize, shnum)

    def load_symbols(self, shoff, shentsize, shnum):
        syms = []
        if shutil.which("nm"):
            for flags in ([], ["-D"]):
                p = subprocess.run(["nm", "-C", "--defined-only", *flags, self.path], capture_output=True, text=True)
                for l in p.stdout.splitlines():
                    parts = l.split(" ", 2)
                    if len(parts) == 3 and parts[1] in "tTwWiu" and parts[0]:
                        try: syms.append((int(parts[0], 16), parts[2]))
                        except ValueError: pass
                if syms:
                    self.dynamic_only = bool(flags)
                    break
        else:
            self.f.seek(shoff); sh = self.f.read(shentsize * shnum)
            secs = [struct.unpack_from("<IIQQQQIIQQ", sh, i * shentsize) for i in range(shnum)]
            for s in secs:
                if s[1] not in (2, 11): continue
                strtab = secs[s[6]]
                self.f.seek(strtab[4]); strs = self.f.read(strtab[5])
                self.f.seek(s[4]); data = self.f.read(s[5])
                for j in range(0, len(data) - 23, 24):
                    name, info, _, shndx, value, _ = struct.unpack_from("<IBBHQQ", data, j)
                    if info & 0xf == 2 and shndx and value:
                        syms.append((value, strs[name:strs.index(b"\0", name)].decode("utf8", "replace")))
                if syms and s[1] == 2: break
            self.dynamic_only = bool(syms) and not any(s[1] == 2 for s in secs)
        syms.sort()
        self.syms = [a for a, _ in syms]; self.names = [n for _, n in syms]

    def vaddr(self, off):
        for o, v, sz in self.loads:
            if o <= off < o + sz: return off - o + v
        return None

    def symbol(self, va):
        i = bisect.bisect_right(self.syms, va) - 1
        if i < 0: return None, None
        return self.names[i], self.syms[i]

    def symbol_end(self, start):
        i = bisect.bisect_right(self.syms, start)
        while i < len(self.syms) and self.syms[i] == start: i += 1
        return self.syms[i] if i < len(self.syms) else start + 4096

    def bytes_at(self, off, n):
        if not self.f or off < 0: return b""
        self.f.seek(off); return self.f.read(n)


def after_call(b):
    """b: the 7 bytes before a candidate return address. True if one of them starts a call."""
    if len(b) < 7: return False
    if b[2] == 0xE8: return True  # call rel32
    for k in (5, 4, 3, 2, 1, 0):  # ff /2: call r/m64, 2 to 7 bytes long
        if b[k] == 0xFF and (b[k + 1] >> 3) & 7 == 2: return True
    return False


class Space:
    def __init__(self, d):
        self.maps = []; self.elves = {}
        for l in open(os.path.join(d, "maps.txt")):
            f = l.split(None, 5)
            if len(f) < 5 or "x" not in f[1]: continue
            a, b = (int(x, 16) for x in f[0].split("-"))
            path = f[5].strip() if len(f) > 5 else ""
            self.maps.append((a, b, int(f[2], 16), path))
        self.maps.sort(); self.starts = [m[0] for m in self.maps]
        self.cache = {}

    def elf(self, path):
        if path not in self.elves: self.elves[path] = Elf(path.replace(" (deleted)", ""))
        return self.elves[path]

    def where(self, a):
        """(dso, function, function start vaddr, vaddr, file offset), cached."""
        r = self.cache.get(a)
        if r: return r
        i = bisect.bisect_right(self.starts, a) - 1
        if i < 0 or a >= self.maps[i][1]:
            r = ("?", f"?{a:#x}", None, None, None)
        else:
            s, _, off, path = self.maps[i]
            dso = os.path.basename(path) or "[anon]"
            if not path.startswith("/"):
                r = (dso, path or f"[anon]+{a - s:#x}", None, None, None)
            else:
                e = self.elf(path); fo = a - s + off; va = e.vaddr(fo)
                name, fstart = e.symbol(va) if va is not None else (None, None)
                if name and e.dynamic_only: name = "~" + name
                r = (dso, name or f"{dso}+{va or fo:#x}", fstart, va, fo)
        self.cache[a] = r
        return r

    def is_return(self, a):
        k = ("ret", a)
        if k in self.cache: return self.cache[k]
        i = bisect.bisect_right(self.starts, a) - 1
        ok = False
        if i >= 0 and a < self.maps[i][1] and self.maps[i][3].startswith("/"):
            s, _, off, path = self.maps[i]
            ok = after_call(self.elf(path).bytes_at(a - s + off - 7, 7))
        self.cache[k] = ok
        return ok


def pct(x, t): return f"{100.0 * x / t:5.1f}%" if t else "  -  "


def short(name, n=110): return name if len(name) <= n else name[:n - 3] + "..."


def print_stacks(d, frames):
    """A stack dump: per thread the pc, then the words of its stack that point just behind a call
    instruction (return addresses of live frames, or old ones left in a frame: an estimate)."""
    meta = json.load(open(os.path.join(d, "stacks.json")))
    sp = Space(d)
    ts = meta.get("threads", [])
    s = meta.get("summary", {})
    print(f"{d}: {len(ts)} threads of pid {meta.get('pid')} at {meta.get('time')}: {meta.get('why')}")
    print(f"  stacks: {s.get('by_signal')} from the signal handler, {s.get('by_syscall')} from outside (blocking SIGPROF, "
          f"waiting in a system call), {s.get('without_stack')} without; read by {meta.get('stack_read')}")
    groups = collections.OrderedDict()
    for t in ts:
        chain = []
        if t.get("pc"): chain.append(sp.where(int(t["pc"], 16))[1])
        for w in t.get("frames", []):
            a = int(w, 16)
            if sp.is_return(a):
                f = sp.where(a)[1]
                if not chain or chain[-1] != f: chain.append(f)
            if len(chain) >= frames: break
        groups.setdefault(tuple(chain), []).append(t)
    for chain, members in sorted(groups.items(), key=lambda g: (not any(t.get("check") is not None for t in g[1]), -len(g[1]))):
        print()
        for t in members[:12]:
            check = f" check {t['check']}" if t.get("check") is not None else ""
            sysc = (t.get("syscall") or "").split()[:1]
            print(f"  {t['tid']} {t.get('name') or '?'}{check}: {t.get('state')}, cpu {(t.get('cpu_ns') or 0) / 1e9:.3f} s, "
                  f"switches {t.get('voluntary_switches')}/{t.get('involuntary_switches')}, syscall {' '.join(sysc) or '?'}, "
                  f"stack from {t.get('source')}")
        if len(members) > 12: print(f"  ... and {len(members) - 12} more threads with this stack")
        for f in chain: print(f"      {short(f, 120)}")
        if not chain: print("      (no stack)")


def main():
    if len(sys.argv) > 1 and os.path.exists(os.path.join(sys.argv[1], "stacks.json")) \
            and not os.path.exists(os.path.join(sys.argv[1], "samples.bin")):
        ap = argparse.ArgumentParser()
        ap.add_argument("dir")
        ap.add_argument("--frames", type=int, default=24)
        a, _ = ap.parse_known_args()
        return print_stacks(a.dir, a.frames)
    ap = argparse.ArgumentParser()
    ap.add_argument("dir")
    ap.add_argument("--top", type=int, default=30)
    ap.add_argument("--threads", type=int, default=12)
    ap.add_argument("--hot", type=int, default=5, help="functions to disassemble")
    ap.add_argument("--seconds", action="store_true", help="the per-second table")
    ap.add_argument("--no-disasm", action="store_true")
    a = ap.parse_args()
    head, samples = read_samples(a.dir)
    meta = json.load(open(os.path.join(a.dir, "meta.json")))
    names = {t["tid"]: t["name"] for t in meta.get("threads", [])}
    sp = Space(a.dir)
    total = sum(s[2] for s in samples)
    window = (head["end"] - head["start"]) / 1e9
    hz = head["hz"] or 1
    wall = meta.get("clock") == "wall"
    unit = "thread-s (running or waiting)" if wall else "CPU-s"
    print(f"{a.dir}: {len(samples)} samples, weight {total} = {total / hz:.1f} {unit} at {hz} Hz in {window:.1f} s "
          f"(average {total / hz / window if window else 0:.2f} {'threads' if wall else 'cores busy'}); dropped {head['dropped']}; "
          f"timers {meta.get('timers')}; stack read: {meta.get('stack_read')}")
    ts = meta.get("threads", [])
    vw = [(t.get("voluntary_switches_window") or 0, t) for t in ts]
    tv = sum(v for v, _ in vw)
    if tv and window:
        print(f"voluntary context switches in the window (threads alive at the dump): {tv} = {tv / window:.0f}/s; most: "
              + ", ".join(f"{t['tid']} {t['name']} {v / window:.0f}/s" for v, t in sorted(vw, key=lambda x: -x[0])[:8]))
    if wall: print("(wall clock: each thread's voluntary switches include the HZ per second that the sampling causes)")
    blocked = [f"{t['tid']} {t['name']}" for t in meta.get("threads", []) if t.get("blocks_sigprof")]
    if blocked: print(f"threads blocking SIGPROF at the dump (not sampled meanwhile): {len(blocked)}: {', '.join(blocked[:10])}")

    self_w = collections.Counter(); incl_w = collections.Counter(); dso_w = collections.Counter()
    pcs = collections.defaultdict(collections.Counter); fstart = {}
    by_thread = collections.defaultdict(collections.Counter); thread_w = collections.Counter()
    by_sec = collections.defaultdict(collections.Counter); callers = collections.defaultdict(collections.Counter)
    depth = 0
    for tid, t, w, pc, cand in samples:
        dso, fn, fs, va, fo = sp.where(pc)
        self_w[fn] += w; dso_w[dso] += w; thread_w[tid] += w; by_thread[tid][fn] += w
        by_sec[int((t - head["start"]) / 1e9)][fn] += w
        if va is not None: pcs[fn][(dso, va)] += w; fstart[fn] = (dso, fs)
        seen = {fn}; chain = []
        for c in cand:
            if not sp.is_return(c): continue
            cf = sp.where(c)[1]
            chain.append(cf)
            if cf not in seen: seen.add(cf)
        depth += len(chain)
        for f in seen: incl_w[f] += w
        if chain: callers[fn][chain[0]] += w

    print(f"\nby library (self):")
    for d, w in dso_w.most_common(10): print(f"  {pct(w, total)}  {d}")
    print(f"\ntop {a.top} by self (the interrupted pc)                     [first caller found on the stack]")
    for fn, w in self_w.most_common(a.top):
        c = callers[fn].most_common(1)
        print(f"  {pct(w, total)} {w:7d}  {short(fn)}" + (f"\n                    <- {short(c[0][0], 100)} ({pct(c[0][1], w).strip()})" if c else ""))
    print(f"\ntop {a.top} by inclusive (pc or a return address on the stack; estimate; {depth / max(1, len(samples)):.1f} return addresses per sample)")
    for fn, w in incl_w.most_common(a.top): print(f"  {pct(w, total)} {w:7d}  {short(fn)}")

    print(f"\nthreads (top {a.threads} by samples, with their top 5 self)")
    groups = collections.Counter()
    for tid, w in thread_w.items(): groups[names.get(tid, "?")] += w
    print("  by name: " + ", ".join(f"{n or '?'} {pct(w, total).strip()}" for n, w in groups.most_common(12)))
    for tid, w in thread_w.most_common(a.threads):
        t = next((t for t in ts if t["tid"] == tid), {})
        vs = t.get("voluntary_switches_window")
        print(f"  {tid} {names.get(tid, '?')}: {pct(w, total).strip()} ({w / hz:.2f} {unit})"
              + (f", {vs / window:.0f} voluntary switches/s" if vs is not None and window else ""))
        for fn, x in by_thread[tid].most_common(5): print(f"      {pct(x, w)}  {short(fn, 100)}")

    secs = sorted(by_sec)
    if a.seconds or len(secs) <= 30:
        print(f"\nper second: {unit} sampled, then the top 3 self")
        for s in secs:
            c = by_sec[s]; w = sum(c.values())
            print(f"  {s:4d} s  {w / hz:6.2f}  " + "; ".join(f"{pct(x, w).strip()} {short(fn, 50)}" for fn, x in c.most_common(3)))

    if a.no_disasm or not shutil.which("objdump"):
        if not a.no_disasm: print("\n(no objdump: disassembly left out)")
        return
    for fn, w in self_w.most_common(a.hot):
        if fn not in fstart or fstart[fn][1] is None: continue
        dso, fs = fstart[fn]
        path = next((m[3] for m in sp.maps if os.path.basename(m[3]) == dso), None)
        e = sp.elf(path); fe = e.symbol_end(fs)
        hot = pcs[fn]
        size = fe - fs
        if size > 64 * 1024:
            lo = min(v for _, v in hot) - 64; fe = max(v for _, v in hot) + 16; fs = max(fs, lo)
        p = subprocess.run(["objdump", "-d", "-C", "--no-show-raw-insn", f"--start-address={fs:#x}", f"--stop-address={fe:#x}",
                            path.replace(" (deleted)", "")], capture_output=True, text=True)
        lines = [l for l in p.stdout.splitlines() if l[:1] == " " and ":" in l]
        addr = []
        for l in lines:
            try: addr.append(int(l.split(":", 1)[0].strip(), 16))
            except ValueError: addr.append(None)
        locks = sum("lock " in l for l in lines); pauses = sum("\tpause" in l or " pause" in l for l in lines)
        print(f"\n{pct(w, total).strip()} self: {short(fn, 120)}  ({dso}, {size} bytes, {locks} lock-prefixed, {pauses} pause)")
        print("  samples on the instruction about to run; the one before it is often the one that cost")
        keep = set()
        for i, ad in enumerate(addr):
            if ad is not None and hot.get((dso, ad)): keep.update(range(max(0, i - 3), i + 2))
        last = -2
        for i in sorted(keep):
            if i >= len(lines): continue
            if i != last + 1: print("  ...")
            c = hot.get((dso, addr[i]), 0)
            print(f"  {pct(c, w) if c else '      '} {lines[i].strip()}")
            last = i


if __name__ == "__main__":
    main()
