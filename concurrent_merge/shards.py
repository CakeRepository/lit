"""Immutable unit ownership for workers sharing a changing footprint store."""

from hashlib import sha256
import json
import os
import re
import stat
import tempfile


def _assign(names, weights, shards, pinned):
    """Deal heavy units first, breaking ties by name and then worker number."""
    loads = [0.0] * shards
    pool = []
    for name in names:
        if name in pinned:
            loads[0] += weights.get(name, 0.1)
            yield name, 0
        else:
            pool.append(name)
    for name in sorted(pool, key=lambda n: (-weights.get(n, 0.1), n)):
        target = loads.index(min(loads))
        loads[target] += weights.get(name, 0.1)
        yield name, target


def shard_of(names, weights, shard, shards, pinned=()):
    """Compute one shard for a fixed set of names and weights."""
    return sorted(n for n, i in _assign(names, weights, shards, set(pinned)) if i == shard)


def _digest(data):
    # Match json_paths::sorted in the native reader, including Unicode escapes.
    return sha256(json.dumps(data, sort_keys=True).encode()).hexdigest()


def machine_units(names, groups, partition):
    """Validate the whole assignment before any store can influence local work."""
    index, count = partition
    if not (1 <= index <= count and isinstance(groups, list) and len(groups) == count):
        raise ValueError("Expected one unit list per partition")
    if not all(isinstance(g, list) and all(isinstance(n, str) for n in g) for g in groups):
        raise ValueError("Expected one unit list per partition")
    if sorted(n for group in groups for n in group) != names:
        raise ValueError("Partitions must cover every unit exactly once")
    return sorted(groups[index - 1]), _digest(groups)


def validate_run(run, mode):
    if not isinstance(run, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}", run):
        raise ValueError("Invalid shard run ID")
    if mode not in ("shadow", "enforce"):
        raise ValueError("Only shadow and enforce can produce shard run receipts")


def plan_key(job, commit, mode, shards, names, pinned):
    return _digest(["lit-shards-v1", job, commit, mode, shards,
                    [[name, name in pinned] for name in names]])


def fingerprint(key, order):
    return _digest([key, order])


def _publish(path, data):
    """Link a complete file once. A losing worker must use the winner's map."""
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = tempfile.NamedTemporaryFile("w", encoding="utf8", dir=path.parent, delete=False)
    try:
        with tmp:
            json.dump(data, tmp)
        try:
            os.link(tmp.name, path)
        except FileExistsError:
            pass
    finally:
        os.unlink(tmp.name)


def claim(directory, commit, mode, decisions, required, shard, shards, pinned):
    """Return the original count-based interface for callers of claim."""
    mine, digest, skipped = allocation(directory, commit, mode, decisions, required, shard, shards, pinned)
    return mine, digest, len(skipped)


def allocation(directory, commit, mode, decisions, required, shard, shards, pinned):
    """Assign every unit once, then apply this worker's own execution decisions."""
    names = sorted(decisions)
    pinned = set(pinned)
    key = plan_key(directory.name, commit, mode, shards, names, pinned)
    path = directory / "shards" / (key + ".json")
    required = set(required)
    if shards == 1:
        return ([n for n in names if n in required], fingerprint(key, [0] * len(names)),
                [n for n in names if n not in required])
    if not path.exists():
        weights = {n: d.get("prior_seconds") or 0.1 for n, d in decisions.items()}
        # Preserve the weighted split of today's work. Even a reusable unit
        # needs an owner in case a later worker must run it.
        owners = dict(_assign((n for n in names if n in required), weights, shards, pinned))
        owners.update(_assign((n for n in names if n not in required), weights, shards, pinned))
        order = [owners[n] for n in names]
        _publish(path, dict(owners=order, digest=fingerprint(key, order)))

    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError(f"Invalid shard plan: {path}")
    data = json.loads(path.read_text(encoding="utf8"))
    order = data.get("owners") if isinstance(data, dict) else None
    if (not isinstance(order, list) or len(order) != len(names)
            or any(type(i) is not int or not 0 <= i < shards or (n in pinned and i != 0)
                   for n, i in zip(names, order))
            or data.get("digest") != fingerprint(key, order)):
        raise ValueError(f"Invalid shard plan: {path}")
    owned = [n for n, i in zip(names, order) if i == shard]
    mine = [n for n in owned if n in required]
    return mine, data["digest"], [n for n in owned if n not in required]
