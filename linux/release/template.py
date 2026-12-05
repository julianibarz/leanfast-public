#!/usr/bin/env python3
"""Writes the configuration template of a release from linux/leanfast.linux.json.

    template.py LINUX_JSON TOOLCHAIN_ID > etc/leanfast.json.template

The values that differ per machine become placeholders, which install.sh fills in:
    @STATE@              directory for the socket, the spool, the store and the log
    @TOOLCHAIN@          the Lean toolchain (the release's `toolchain` link points there)
    @DEPS_FINGERPRINT@   names the Mathlib build (static roots); change it whenever that build changes
    @BUG_DIR@, @FAILOVER@  bug bundles and the servers to fail over to
    "@CONCURRENCY@", "@THREAD_BUDGET@", "@MEMORY_*_GB@"  the machine's size (install.sh measures it)
"""
import sys

src, toolchain_id = sys.argv[1], sys.argv[2]
text = open(src).read()
subs = [
    ('"~/lefttosolve/leanfast/run/leanfastd.sock"', '"@STATE@/run/leanfastd.sock"'),
    ('"~/lefttosolve/leanfast/run/spool"', '"@STATE@/run/spool"'),
    ('"~/lefttosolve/leanfast/store-server"', '"@STATE@/store"'),
    ('"~/.elan/toolchains/leanprover--lean4---v4.33.1/bin/lean"', '"@TOOLCHAIN@/bin/lean"'),
]
for a, b in subs:
    if text.count(a) != 1: sys.exit(f"{src}: expected one {a}")
    text = text.replace(a, b)
lines = []
for l in text.splitlines():
    k = l.strip().split(":", 1)[0].strip('"')
    if k == "toolchain_id": l = f'  "toolchain_id": "{toolchain_id}",'
    if k == "deps_fingerprint": l = '  // PER MACHINE: names the Mathlib build; change it whenever that build changes.\n  "deps_fingerprint": "@DEPS_FINGERPRINT@",'
    if k in ("socket", "spool", "store", "stock_lean"): l = "  // PER MACHINE (install.sh)\n" + l
    if k == "bug_dir": l = '  // PER MACHINE (install.sh --bug-dir)\n  "bug_dir": "@BUG_DIR@",'
    if k == "failover_sockets": l = '  // PER MACHINE (install.sh --failover): the previous release\'s server, if it runs beside this one\n  "failover_sockets": ["@FAILOVER@"],'
    if k == "capacity_file": l = "  // PER MACHINE: the swarm's capacity file, if the machine has one.\n" + l
    sized = {"concurrency": "CONCURRENCY", "thread_budget": "THREAD_BUDGET", "memory_soft_gb": "MEMORY_SOFT_GB",
             "memory_hard_gb": "MEMORY_HARD_GB", "memory_abort_gb": "MEMORY_ABORT_GB",
             "memory_check_gb": "MEMORY_CHECK_GB", "memory_solo_gb": "MEMORY_SOLO_GB",
             "memory_idle_restart_gb": "MEMORY_IDLE_GB"}
    if k in sized:
        l = f'  // PER MACHINE (install.sh sizes it from the machine)\n  "{k}": "@{sized[k]}@",'
    lines.append(l)
body = "\n".join(lines)
body = body[body.index("{"):]  # the source's own header describes the benchmark box
head = ("// leanfast release configuration, written by install.sh from etc/leanfast.json.template.\n"
        "// PER MACHINE marks what install.sh fills in or what to review on a new machine. Every setting is\n"
        "// explained in rust/leanfast.example.json in the source.\n")
print(head + body)
