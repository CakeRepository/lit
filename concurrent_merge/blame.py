"""Name the change that broke a combined run, from what the failing tests read.

A group of changes is tested once, as one tree. When test files fail, each
failing file's footprint (every repository path it read or listed, recorded by
cached-units) says which changes it could have seen: a change is a suspect for
a failing file when it added, changed or deleted a path the file read, or
changed the entries of a directory the file listed. A change no failing file
could see cannot have caused the failure, so:

- one suspect: that change goes back to its author; the rest of the group is
  retested without it (only the files it could have touched need to run).
- several suspects: only they are split, by bisecting; the others stay.
- no suspect: no change in the group explains it, as far as the footprints
  see. Rerun the failing files on the base alone: if they fail there too, the
  base is broken and every change waits; if they pass, something the footprints
  missed (an installed dependency, say) changed, so bisect the whole group.

Listings are counted conservatively: any change under a listed directory is a
suspect, though only additions and deletions change what a listing returns.
"""

import json
from pathlib import Path
import subprocess

from .engine import git


def changed_paths(workdir, base, head):
    """Paths a change adds, modifies or deletes relative to base (renames count both ends)."""
    out = subprocess.run(
        [*git(workdir), "diff", "--no-renames", "--name-only", "-z", base, head],
        cwd=workdir, capture_output=True, check=True,
    ).stdout
    return {p.decode("utf8", "surrogateescape") for p in out.split(b"\0") if p}


def parents(path):
    parts = path.split("/")[:-1]
    return {"/".join(parts[:i]) for i in range(len(parts) + 1)}


def _executions(reads):
    # A single footprint keeps its original shape. Only our collector makes tuples.
    return reads if isinstance(reads, tuple) else (reads,)


def group_failures(reports):
    """Keep every execution of the same unit across receipts, artifacts and runs."""
    grouped = {}
    for report in reports:
        for unit, reads in report.items():
            grouped.setdefault(unit, []).extend(_executions(reads))
    return {unit: rows[0] if len(rows) == 1 else tuple(rows) for unit, rows in grouped.items()}


def _hits(reads, changes):
    """Changes visible to this execution. An incomplete trace could have seen any change."""
    if not isinstance(reads, dict):
        # A wire receipt must contain one footprint per name. An invalid row
        # cannot explain a failure, even if another receipt names a change.
        return ()
    if reads.get("incomplete"):
        return tuple(sorted(changes))
    seen = set(reads.get("tracked", ())) | set(reads.get("absent", ()))
    listed = set(reads.get("listings", ()))
    return tuple(sorted(
        cid for cid, paths in changes.items()
        if any(p in seen or parents(p) & listed for p in paths)
    ))


def _observations(failed, changes):
    return {unit: sorted({_hits(row, changes) for row in _executions(reads)})
            for unit, reads in failed.items()}


def _summary(observations):
    return {unit: sorted({cid for row in rows for cid in row}) for unit, rows in observations.items()}


def suspects(failed, changes):
    """{failing unit: change ids visible to any execution of it}."""
    return _summary(_observations(failed, changes))


def verdict(failed, changes):
    """What to do about a failed group: action eject, bisect or rerun-on-base, with the ids."""
    observations = _observations(failed, changes)
    result = dict(suspects=_summary(observations))
    distinct = {u: [list(row) for row in rows] for u, rows in observations.items() if len(rows) > 1}
    if distinct:
        result["observations"] = distinct
    unexplained = sorted(u for u, rows in observations.items() if () in rows)
    if unexplained:
        return dict(action="rerun-on-base", rerun=unexplained, eject=[],
                    bisect=sorted(changes), keep=[], **result)
    # Two executions that each saw just one change give two independent answers.
    # Combining their paths before this step would turn both into suspects.
    evidence = {row for rows in observations.values() for row in rows}
    certain = {hits[0] for hits in evidence if len(hits) == 1}
    doubt = sorted({c for hits in evidence if certain.isdisjoint(hits) for c in hits})
    keep = sorted(set(changes) - certain - set(doubt))
    return dict(action="bisect" if doubt else "eject", rerun=[], eject=sorted(certain),
                bisect=doubt, keep=keep, **result)


def failed_reads(receipts):
    """Merge the failed units' reads from cached-units receipts."""
    return group_failures(json.loads(Path(path).read_text(encoding="utf8")).get("failed_reads") or {}
                          for path in receipts)
