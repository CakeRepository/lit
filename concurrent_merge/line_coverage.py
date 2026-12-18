"""Dependencies supported by a test's LCOV report, independent of the JS parser.

A line hit does not identify a column. It can belong to *any* enclosing
function, even when all the interior lines have zero hits. Preserve that
ambiguity in the test record. The caller must stamp the unit, not the shared
blob table, because two runs of the same file can use different collectors.
"""
from bisect import bisect_left, bisect_right
from pathlib import Path
import posixpath

from . import symbols

FORMAT = "inclusive-v1"


def dependencies(table, hits):
    """Exclude a function only when its observed lines all have zero hits."""
    lines = sorted(hits)
    positive = [n for n in lines if hits[n]]
    required = {""}
    for name, span in table["symbols"].items():
        start, end = span["start"], span["end"]
        if (bisect_left(lines, start) == bisect_right(lines, end)
                or bisect_left(positive, start) < bisect_right(positive, end)):
            required.add(name)
    return sorted(required)


def read(text, cwd, prefix):
    """Union hits across aliases. A malformed or unfinished record disables refinement."""
    files = {}
    current = None
    for line in text.splitlines():
        if line.startswith("SF:"):
            src = line[3:]
            if current is not None or not src or src != src.strip():
                return {}
            path = posixpath.normpath(posixpath.join(cwd, src))
            if path.startswith("/"):
                if not path.startswith(prefix):
                    return {}
                path = path[len(prefix):]
            current = files.setdefault(path, {})
        elif line.startswith("DA:"):
            fields = line[3:].split(",", 2)
            if (current is None or len(fields) < 2 or
                    any(not x.isascii() or not x.isdigit() or len(x) > 19 for x in fields[:2])):
                return {}
            number, hits = map(int, fields[:2])
            if not number or max(number, hits) >= 2**63:
                return {}
            current[number] = current.get(number, False) or hits > 0
        elif line == "end_of_record":
            if current is None:
                return {}
            current = None
    return files if current is None else {}


def unit_records(workdir, cwd, units, coverage, patterns, tracked):
    """Return required functions per passing unit and digests per tracked blob."""
    root = Path(workdir)
    needed = {p for u in units.values() for p in u["tracked"] if symbols.wanted(p, patterns)}
    tables = symbols.declarations(root, needed)
    prefix = root.as_posix().rstrip("/") + "/"
    out = {}
    for name, unit in units.items():
        report = coverage.get(name)
        if unit["exit_code"] != 0 or not report or not Path(report).is_file():
            continue
        try:
            hits = read(Path(report).read_text(encoding="utf8"), cwd, prefix)
        except (OSError, UnicodeError):
            continue
        kept = {
            p: dependencies(tables[p], hits[p]) for p in unit["tracked"]
            if tables.get(p) and hits.get(p)
        }
        if kept:
            out[name] = kept
    versions = {tracked[p][1]: symbols.digests(t) for p, t in tables.items() if t and p in tracked}
    return out, versions
