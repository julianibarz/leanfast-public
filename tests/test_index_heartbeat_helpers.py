"""Check heartbeat-test parsing and comparisons without Lean: python3 tests/test_index_heartbeat_helpers.py."""
import ast
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import re
from unittest.mock import mock_open, patch

ROOT = Path(__file__).resolve().parent.parent
for name in ("tests/test_index_heartbeats.py", "tests/test_index_clock.py"):
    ast.parse((ROOT / name).read_text(), filename=name)
print("Python syntax: 2 files passed")

spec = importlib.util.spec_from_file_location("hb", ROOT / "tests/test_index_heartbeats.py")
hb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hb)
text = (ROOT / "tests/data/hbprobe-mathlib.lean").read_text()
lines = [i for i, line in enumerate(text.splitlines(), 1) if line.strip() == "hb"]
values = [10, 110, 20, 220, 30, 330, 40, 440]
records = [f"/a:path/probe.lean:{line}:2: info: hb {n}\n" for line, n in zip(lines, values)]
out = "".join(records[::-1])
expected = dict(zip(("first_apply", "second_apply", "t3_exact", "rw"), (100, 200, 300, 400)))
assert hb.probe_costs(text, out) == expected
rejected = 0
for malformed in ("".join(records[:-1]), out + records[0], "hb 123\n"):
    try:
        hb.probe_costs(text, malformed)
    except ValueError:
        rejected += 1
assert rejected == 3
print("Mathlib parser: out-of-order readings passed; 3 malformed outputs rejected")


class AfterRun:
    def __init__(self, extra):
        self.extra = extra
        self.texts = []

    def stock(self, name, source):
        assert "FIRST" not in source and "AFTER" not in source and "TACTIC" not in source
        self.texts.append(source)
        first = re.search(r"hbm (first_\w+) apply", source).group(1)
        return 0, f"hbd {first} 10000\nhbd later 1000\n"

    def ours(self, name, source):
        first = re.search(r"hbm (first_\w+) apply", source).group(1)
        return 0, f"hbd {first} 10000\nhbd later {1000 + self.extra}\n"


with contextlib.redirect_stdout(io.StringIO()):
    good = AfterRun(hb.FIRST_TOL)
    hb.after_first(good)
    assert not hb.failures
    assert len(set(good.texts)) == 2
    hb.after_first(AfterRun(11200000))
    assert len(hb.failures) == 2
    hb.failures.clear()
print("After-first comparator: 2 tactic variants pass at tolerance; both reject a duplicate build charge")


class ProbeRun:
    def stock(self, name, source):
        return 0, out

    def ours(self, name, source):
        return 0, out


with contextlib.redirect_stdout(io.StringIO()):
    hb.mathlib(ProbeRun())
    assert not hb.failures
print("Optional Mathlib comparator: 4 synthetic deltas x 3 checks passed")

with contextlib.redirect_stdout(io.StringIO()):
    for value in (0, 1024, None):
        record = {"event": "prime", "ms": 1, "bytes": value, "bytesKind": "process-private-growth"}
        with patch("builtins.open", mock_open(read_data=json.dumps(record) + "\n")):
            hb.prime_bytes("unused")
    assert not hb.failures
    for record in ({"event": "prime", "ms": 1},
                   {"event": "prime", "ms": 1, "bytes": -1, "bytesKind": "process-private-growth"}):
        with patch("builtins.open", mock_open(read_data=json.dumps(record) + "\n")):
            hb.prime_bytes("unused")
    assert len(hb.failures) == 2
print("Prime log validation: 3 valid measures passed; 2 invalid measures rejected")
