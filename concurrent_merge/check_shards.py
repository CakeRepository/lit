"""Reconstruct a single attempt from trusted cached-units receipts."""

import re

from .shards import fingerprint, plan_key, validate_run
from .unit_store import job_dir


class ShardFailures(ValueError):
    """All workers accounted for, but at least one executed test failed."""

    def __init__(self, summary, failed, unsound):
        super().__init__("Shard reported a failure or incomplete verdict")
        self.report = dict(summary, exit_code=1, failed=sorted(failed), unsound=sorted(unsound))


def _names(row, key):
    names = row.get(key)
    if (not isinstance(names, list) or any(not isinstance(n, str) for n in names)
            or len(set(names)) != len(names)):
        raise ValueError(f"Invalid shard field: {key}")
    return set(names)


def _count(row, key):
    n = row.get(key)
    if type(n) is not int or n < 0:
        raise ValueError(f"Invalid shard field: {key}")
    return n


def _coverage(row, expected, mode):
    failed = _names(row, "failed")
    unsound = _names(row, "unsound")
    reads = row.get("failed_reads")
    if (_count(row, "exit_code") != int(bool(failed))
            or not isinstance(reads, dict) or reads.keys() != failed):
        raise ValueError("Inconsistent shard failure evidence")
    ran = _names(row, "shard_executed")
    skipped = _names(row, "shard_skipped")
    batch = row.get("batch", {})
    if batch is not None:
        if mode != "enforce" or not isinstance(batch, dict) or not ran or _count(batch, "files") != len(ran):
            raise ValueError("Inconsistent shard batch")
        code, traced = batch.get("exit_code"), _count(batch, "traced")
        if (type(code) is not int or not -(2**31) <= code < 2**31
                or batch.get("traced_after") is not bool(traced)
                or not len(failed) <= traced <= len(ran) or (code == 0) != (traced == 0)):
            raise ValueError("Inconsistent shard batch retry")
    reusable = _names(row, "reusable")
    decisions = row.get("decisions")
    if (not isinstance(decisions, dict) or reusable & decisions.keys()
            or reusable | decisions.keys() != expected or _count(row, "units") != len(expected)
            or _count(row, "predicted_reusable") != len(reusable)):
        raise ValueError("Shard test list differs from the expected suite")
    audited = _count(row, "audited")
    reused = _count(row, "reused")
    if (ran & skipped or not skipped <= reusable or _count(row, "ran") != len(ran)
            or _count(row, "shard_reused") != len(skipped) or len(skipped) > reused
            or audited > len(reusable)
            or (mode == "shadow" and reused != 0)
            or (mode == "enforce" and (reused + audited != len(reusable) or len(ran & reusable) > audited))):
        raise ValueError("Inconsistent shard execution or reuse")
    if not failed <= ran or unsound != failed & reusable:
        raise ValueError("Inconsistent shard failure evidence")
    return ran, skipped, failed, unsound


def check_shards(receipts, *, run, job, commit, mode, shards, units, pinned=()):
    """Check exact worker and unit coverage against independent coordinator inputs."""
    validate_run(run, mode)
    job_dir(".", job)
    if not isinstance(commit, str) or not re.fullmatch(r"[0-9a-f]{40}([0-9a-f]{24})?", commit):
        raise ValueError("Expected a full commit ID")
    names = sorted(units)
    expected, pins = set(names), set(pinned)
    if not names or len(expected) != len(names) or type(shards) is not int or shards < 1:
        raise ValueError("Expected a nonempty distinct test list and a positive shard count")

    workers, owners, ran = set(), {}, 0
    plan = None
    failed, unsound = set(), set()
    for row in receipts:
        if (not isinstance(row, dict) or row.get("shard_run") != run
                or row.get("job") != job or row.get("commit") != commit or row.get("mode") != mode):
            raise ValueError("Shard receipt does not match the expected attempt")
        part = row.get("shard")
        if not isinstance(part, str) or not re.fullmatch(rf"[1-9][0-9]*/{shards}", part):
            raise ValueError("Invalid shard number")
        worker = int(part.split("/")[0]) - 1
        if worker >= shards or worker in workers:
            raise ValueError("Invalid or duplicate shard")
        workers.add(worker)
        if not isinstance(row.get("shard_plan"), str) or (plan is not None and plan != row["shard_plan"]):
            raise ValueError("Missing or conflicting shard plans")
        plan = row["shard_plan"]
        executed, skipped, failures, misses = _coverage(row, expected, mode)
        failed.update(failures)
        unsound.update(misses)
        ran += len(executed)
        for name in executed | skipped:
            if name not in expected or name in owners or (name in pins and worker != 0):
                raise ValueError("Unexpected, duplicate or misplaced test")
            owners[name] = worker
    if len(workers) != shards or owners.keys() != expected:
        raise ValueError("Incomplete shard coverage")
    key = plan_key(job, commit, mode, shards, names, pins)
    if plan != fingerprint(key, [owners[n] for n in names]):
        raise ValueError("Shard ownership does not match the plan")
    summary = dict(job=job, commit=commit, mode=mode, shard_run=run, shard_plan=plan,
                   shards=shards, units=len(names), ran=ran, reused=len(names) - ran)
    # Never offer a partial retry list. A missing worker or conflicting plan
    # invalidates the attempt even if another worker reported a test failure.
    if failed:
        raise ShardFailures(summary, failed, unsound)
    return summary
