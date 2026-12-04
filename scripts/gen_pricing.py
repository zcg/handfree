"""Print the PRICING table of src/pricing.rs from FreeHand's runtime/agent.py PRICING, or check the table against it.

    python3 scripts/gen_pricing.py               # the rows, to paste into src/pricing.rs
    python3 scripts/gen_pricing.py --check       # exit 1 and name the rows that differ
"""
import re
import sys
from pathlib import Path

from freehand.runtime.agent import PRICING

KEYS = ("input", "cached_input", "cache_write", "output")


def per_million(rates):
    return tuple(round(rates[k] * 1e6, 6) for k in KEYS)


def expected():
    rows = {}
    for name, p in PRICING.items():
        long = (per_million(p["long"]), p.get("long_above")) if "long" in p else None
        rows[name] = (per_million(p), long)
    return rows


def rust_row(name, row):
    fmt = lambda t: "(" + ", ".join(repr(x) for x in t) + ")"
    std, long = row
    if long is None:
        tail = "None"
    else:
        above = "None" if long[1] is None else f"Some({float(long[1])!r})"
        tail = f"Some(({fmt(long[0])}, {above}))"
    return f'    ("{name}", {fmt(std)}, {tail}),'


def parsed(source):
    num = r"[0-9_.]+"
    tup = rf"\(({num}), ({num}), ({num}), ({num})\)"
    rows = {}
    for m in re.finditer(rf'\("([^"]+)", {tup}, (None|Some\(\({tup}, (None|Some\(({num})\))\)\))\)', source):
        g = m.groups()
        f = lambda xs: tuple(round(float(x.replace("_", "")), 6) for x in xs)
        long = None if g[5] == "None" else (f(g[6:10]), None if g[11] is None else int(float(g[11].replace("_", ""))))
        rows[g[0]] = (f(g[1:5]), long)
    return rows


if __name__ == "__main__":
    want = expected()
    if "--check" not in sys.argv:
        for name, row in want.items():
            print(rust_row(name, row))
        sys.exit(0)
    have = parsed((Path(__file__).resolve().parent.parent / "src" / "pricing.rs").read_text())
    bad = sorted(n for n in want.keys() | have.keys() if want.get(n) != have.get(n))
    for n in bad:
        print(f"{n}: FreeHand {want.get(n)}, src/pricing.rs {have.get(n)}")
    print(f"{len(want) - len(bad)} of {len(want)} models match" if not bad else f"{len(bad)} rows differ")
    sys.exit(1 if bad else 0)
