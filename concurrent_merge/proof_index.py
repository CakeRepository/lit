"""Membership of the last completed proof import, independent of leftover files."""

from hashlib import sha256
import json
from pathlib import Path
import stat

from .cache import _generation, _invalidate
from .engine import write_json


SNAPSHOT = "@lit-proof-store.json"  # @ cannot begin a job name.
KIND = "lit-proof-store-v1"
SIGNERS_INDEX = "proof-signers.json"
_ABSENT = object()


def _id(name):
    return sha256(name.encode("utf8")).hexdigest()[:32]


def unit_path(directory, name, generation=0):
    # Proof imports always use the original path. Only a local trace can
    # publish in the generation following a failed prediction.
    suffix = f".recheck-{generation}" if generation else ""
    return directory / "units" / (_id(name) + suffix + ".json")


def generation(directory, name):
    return _generation(directory / "invalidations" / "units" / _id(name))


def invalidate(directory, name):
    _invalidate(directory / "invalidations" / "units" / _id(name))


def _optional(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return _ABSENT
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"Invalid proof index: {path}")
    return json.loads(path.read_text(encoding="utf8"))


def _jobs(snapshot):
    if (not isinstance(snapshot, dict) or snapshot.get("kind") != KIND
            or not isinstance(snapshot.get("jobs"), dict)):
        raise ValueError("Unknown proof store format")
    return snapshot["jobs"]


def digest(index):
    return sha256(json.dumps(index, sort_keys=True).encode()).hexdigest()


def begin(store, has_jobs):
    """Publish an empty set before changing files. An interrupted write stays empty."""
    path = Path(store) / SNAPSHOT
    previous = _optional(path)
    if previous is not _ABSENT:
        _jobs(previous)
    if has_jobs or path.parent.exists():
        write_json(path, dict(jobs={}, kind=KIND))


def reset_marker(book, signer):
    """The failure count also distinguishes resets at the same clock time."""
    row = book.data.get(signer, {})
    if row.get("reset"):
        return [row["reset"], row.get("failed", 0)]
    return None


def finish(store, jobs, resets=None):
    if jobs:
        snapshot = dict(jobs=dict(sorted(jobs.items())), kind=KIND)
        if resets:
            snapshot["audit_resets"] = resets
        write_json(Path(store) / SNAPSHOT, snapshot)


class Index:
    """A plain store has no index. An empty or unreadable import allows no records."""

    def __init__(self, directory, book=None):
        self.directory = Path(directory)
        self.rows = {}
        try:
            snapshot = _optional(self.directory.parent / SNAPSHOT)
            if snapshot is not _ABSENT and self.directory.name not in _jobs(snapshot):
                return
            index = _optional(self.directory / SIGNERS_INDEX)
            if snapshot is not _ABSENT:
                if index is _ABSENT or _jobs(snapshot).get(self.directory.name) != digest(index):
                    return
            elif index is _ABSENT:
                self.rows = None
                return
            resets = {} if snapshot is _ABSENT else snapshot.get("audit_resets", {})
            if not isinstance(resets, dict):
                return
            if isinstance(index, dict) and all(
                isinstance(row, list) and all(isinstance(s, str) and s for s in row)
                for row in index.values()
            ):
                # An agreement is indivisible. Never remove just the stale
                # signer and assume the remaining votes still meet quorum.
                self.rows = {
                    name: row for name, row in index.items()
                    if row and (book is None or all(
                        resets.get(s) == reset_marker(book, s) for s in row
                    ))
                }
        except (OSError, ValueError):
            pass

    def signers(self, name):
        return (self.rows or {}).get(name, [])

    def paths(self):
        if self.rows is None:
            return sorted((self.directory / "units").glob("*.json"))
        return sorted(unit_path(self.directory, name) for name in self.rows)

    def allows(self, name, path=None):
        if path is not None:
            try:
                epoch = generation(self.directory, name)
            except (OSError, ValueError):
                return False
            if epoch:
                return self.rows is None and path == unit_path(self.directory, name, epoch)
            if ".recheck-" in path.name and path.name.startswith(_id(name) + ".recheck-"):
                return False
        if self.rows is None:
            return True
        return name in self.rows and (path is None or path == unit_path(self.directory, name))
