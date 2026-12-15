#!/usr/bin/env python3
"""Line coverage of Vigie's product code, from an lcov file, and the gate on it.

Usage: coverage-gate.py <lcov.info> <floor> <ceiling>

Counted: every file under crates/*/src. Left out: crates/vigie-testkit (test-only) and every `#[cfg(test)]` item
(from its attribute line to the closing `}` in column 0, as rustfmt lays it out), so a unit test never counts
toward its own coverage. Prints per-crate and worst-file tables; exits 1 under <floor>, and warns over <ceiling>.
"""
import collections
import re
import sys
from pathlib import Path

lcov, floor, ceiling = Path(sys.argv[1]), float(sys.argv[2]), float(sys.argv[3])


def test_lines(source: str) -> set[int]:
    """The 1-based lines of every `#[cfg(test)]` item: its attributes, then up to its column-0 `}` (or its `;`)."""
    lines = source.split("\n")
    skipped: set[int] = set()
    i = 0
    while i < len(lines):
        if not lines[i].startswith("#[cfg(test)]"):
            i += 1
            continue
        item = i
        while item < len(lines) and lines[item].startswith("#"):
            item += 1
        end = item
        if not (item < len(lines) and lines[item].rstrip().endswith(";")):
            while end < len(lines) and lines[end] != "}":
                end += 1
        skipped.update(range(i + 1, end + 2))
        i = end + 1
    return skipped


per_file: dict[str, list[int]] = {}
current = None
hits: dict[int, int] = {}


def close() -> None:
    if current is None:
        return
    path = Path(current)
    skipped = test_lines(path.read_text()) if path.exists() else set()
    counted = [n for line, n in hits.items() if line not in skipped]
    per_file[current] = [len(counted), sum(1 for n in counted if n > 0)]


for raw in lcov.read_text().splitlines():
    if raw.startswith("SF:"):
        current, hits = raw[3:], {}
    elif raw.startswith("DA:"):
        line, count = raw[3:].split(",")[:2]
        hits[int(line)] = int(count)
    elif raw == "end_of_record":
        close()
        current = None

crates: dict[str, list[int]] = collections.defaultdict(lambda: [0, 0])
rows = []
for name, (total, covered) in per_file.items():
    match = re.search(r"crates/([^/]+)/src/", name)
    if not match or match.group(1) == "vigie-testkit" or total == 0:
        continue
    crates[match.group(1)][0] += total
    crates[match.group(1)][1] += covered
    rows.append((total - covered, total, covered, name.split("crates/", 1)[1]))

all_total = sum(t for t, _ in crates.values())
all_covered = sum(c for _, c in crates.values())
print(f"{'crate':<16} {'lines':>7} {'missed':>7} {'cover':>7}")
for crate, (total, covered) in sorted(crates.items(), key=lambda kv: kv[1][1] - kv[1][0]):
    print(f"{crate:<16} {total:>7} {total - covered:>7} {100 * covered / total:>6.1f}%")
print("\nmost missed lines:")
for missed, total, covered, name in sorted(rows, reverse=True)[:15]:
    print(f"  {name:<52} {missed:>5} of {total:<5} {100 * covered / total:>5.1f}%")
percent = 100 * all_covered / all_total
print(f"\nTOTAL {all_covered}/{all_total} lines = {percent:.2f}% (policy: {floor:g}% to {ceiling:g}%)")
if percent < floor:
    print(f"FAIL: coverage {percent:.2f}% is under the {floor:g}% floor", file=sys.stderr)
    sys.exit(1)
if percent > ceiling:
    print(f"NOTE: coverage {percent:.2f}% is over {ceiling:g}%: say so in the pull request; never pad or delete tests to lower it")
