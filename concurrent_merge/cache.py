"""Run a CI job against a store of earlier footprints on the same trusted runner.

shadow (the default) always runs the job and records whether an earlier
passing footprint predicted the result. enforce skips the job when one does,
except for a random audited fraction that still runs.

The store must live where the job cannot write it, for example a directory
owned by another account on a self-hosted runner. A job that can edit the
store can forge its own reuse.
"""

from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import random
import re
import stat
import sys

from .engine import Repo, write_json
from . import footprint
from .footprint import load, predict, trace

MODES = ("shadow", "enforce")


def validate_audit_rate(rate):
    # In particular, max(NaN, required_share) is NaN. Every draw would miss,
    # even for a proof signer whose entire sample must run.
    if not 0 <= rate <= 1:
        raise ValueError("--audit-rate must be a finite fraction between 0 and 1")


def job_dir(store, job):
    if not re.fullmatch(r"[A-Za-z0-9_.-]+", job) or job in (".", ".."):
        raise ValueError("Job names use letters, digits, '.', '_' and '-'")
    return Path(store) / job


def _counter(directory, command):
    # argv cannot contain NUL. Preserve argument boundaries even for empty arguments.
    key = hashlib.sha256(b"\0".join(map(os.fsencode, command))).hexdigest()
    return directory / "invalidations" / key


def _generation(counter):
    try:
        info = counter.lstat()
    except FileNotFoundError:
        return 0
    if not stat.S_ISREG(info.st_mode) or not info.st_size:
        raise ValueError("Invalid job cache counter")
    return info.st_size


def _invalidate(counter):
    # One atomic append per contradiction. No read-modify-write race, clock
    # ordering assumption or scan through the history of passing records.
    counter.parent.mkdir(parents=True, exist_ok=True)
    with counter.open("ab", buffering=0) as f:
        if f.write(b"!") != 1:
            raise OSError("Could not advance job cache counter")


def _publish(result, write, *args):
    try:
        write(*args)
    except OSError as exc:
        if result is None or result["exit_code"] == 0:
            raise
        # A cache error must never turn a real failure into a second, untraced run.
        print(f"lit: {exc}. Retire this cache store before reuse.", file=sys.stderr)


def footprints(directory, command, limit, *, generation=None):
    if generation is None:
        generation = _generation(_counter(directory, command))
    found = []
    for path in sorted((directory / "footprints").glob("*.json"), reverse=True):
        try:
            manifest = load(path)
        except (ValueError, OSError, json.JSONDecodeError):
            continue
        recorded = manifest.get("cache_generation", 0)
        if (type(recorded) is int and recorded == generation
                and manifest["command"] == list(command) and manifest["exit_code"] == 0):
            found.append((path, manifest))
        if len(found) >= limit:
            break
    return found


def match(repo, workdir, commit, candidates, allow_network, ignore_env=()):
    checked = 0
    for path, manifest in candidates:
        checked += 1
        if not footprint.covers_ignored_environment(manifest, ignore_env):
            continue
        result = predict(
            repo,
            manifest,
            commit,
            env=dict(os.environ),
            host=True,
            allow_network=allow_network,
            workdir=workdir,
        )
        if result["verdict"] == "reusable":
            return path, manifest, checked
    return None, None, checked


def append(ledger, row):
    ledger.parent.mkdir(parents=True, exist_ok=True)
    with ledger.open("a", encoding="utf8") as f:
        f.write(json.dumps(row, sort_keys=True) + "\n")


def prune(directory, keep):
    stored = sorted((directory / "footprints").glob("*.json"))
    for path in stored[: max(0, len(stored) - keep)]:
        path.unlink(missing_ok=True)


def cached_run(
    workdir,
    job,
    store,
    command,
    *,
    mode="shadow",
    ignore_env=(),
    allow_network=False,
    audit_rate=0.0,
    log=None,
    limit=50,
    keep=200,
    rng=random.random,
    clock=None,
):
    validate_audit_rate(audit_rate)
    if mode not in MODES:
        raise ValueError("mode is shadow or enforce")
    workdir = Path(workdir).resolve()
    repo = Repo(workdir)
    commit = repo.out("rev-parse", "HEAD")
    directory = job_dir(store, job)
    started = clock() if clock is not None else datetime.now(timezone.utc)
    digests = Path(store) / "digests.json"
    try:
        footprint.DIGESTS.update(json.loads(digests.read_text(encoding="utf8")))
    except (OSError, ValueError):
        pass
    result = None
    try:
        result = run_once(
            repo, workdir, commit, directory, command, started, mode, ignore_env,
            allow_network, audit_rate, log, limit, keep, rng,
        )
        return result
    finally:
        cache = dict(list(footprint.DIGESTS.items())[-200000:])
        _publish(result, write_json, digests, cache)


def run_once(
    repo, workdir, commit, directory, command, started, mode, ignore_env,
    allow_network, audit_rate, log, limit, keep, rng,
):
    counter = _counter(directory, command)
    generation = _generation(counter)
    candidates = footprints(directory, command, limit, generation=generation)
    prior_path, prior, checked = match(repo, workdir, commit, candidates, allow_network, ignore_env)
    if prior is not None and _generation(counter) != generation:
        prior_path, prior = None, None
    row = dict(
        job=directory.name,
        mode=mode,
        commit=commit,
        started=started.isoformat(),
        compared=checked,
        prior=prior_path.name if prior_path else None,
        prior_commit=prior["commit"] if prior else None,
    )
    audited = prior is not None and mode == "enforce" and rng() < audit_rate
    if prior is not None and mode == "enforce" and not audited:
        append(
            directory / "ledger.jsonl",
            dict(row, decision="reused", exit_code=0, seconds_saved=prior["seconds"]),
        )
        return dict(row, decision="reused", exit_code=0)
    manifest = trace(
        repo, commit, command, log=log, ignore_env=ignore_env, workdir=workdir
    )
    if manifest["exit_code"] == 0 and not manifest["incomplete"]:
        # A run already in flight when another worker disproved a prediction
        # cannot re-establish it, even if its result is published later.
        if generation:
            manifest["cache_generation"] = generation
        stamp = started.strftime("%Y%m%dT%H%M%S%fZ")
        write_json(directory / "footprints" / f"{stamp}-{commit[:12]}.json", manifest)
        prune(directory, keep)
    sound = prior is None or manifest["exit_code"] == prior["exit_code"]
    result = dict(
        row,
        decision="audited" if audited else "ran",
        exit_code=manifest["exit_code"],
        seconds=manifest["seconds"],
        predicted_reuse=prior is not None,
        sound=sound,
        incomplete=manifest["incomplete"],
        network=bool(manifest["network"]),
        reads_git_metadata=manifest["reads_git_metadata"],
    )
    if not sound:
        _publish(result, _invalidate, counter)
    _publish(result, append, directory / "ledger.jsonl", result)
    return result


def report(store, job=None):
    jobs = [job_dir(store, job)] if job else sorted(
        p for p in Path(store).iterdir() if (p / "ledger.jsonl").exists()
    )
    summary = {}
    for directory in jobs:
        rows = [
            json.loads(line)
            for line in (directory / "ledger.jsonl").read_text(encoding="utf8").splitlines()
            if line.strip()
        ]
        ran = [r for r in rows if r["decision"] in ("ran", "audited")]
        predicted = [r for r in ran if r.get("predicted_reuse")]
        summary[directory.name] = dict(
            runs=len(rows),
            executed=len(ran),
            reused=sum(r["decision"] == "reused" for r in rows),
            predicted_reusable=len(predicted),
            unsound=sum(not r["sound"] for r in predicted),
            seconds_executed=round(sum(r.get("seconds", 0) for r in ran), 1),
            seconds_predicted_reusable=round(
                sum(r["seconds"] for r in predicted if r["sound"]), 1
            ),
            seconds_saved=round(sum(r.get("seconds_saved", 0) for r in rows), 1),
            incomplete_runs=sum(bool(r.get("incomplete")) for r in ran),
        )
    return summary
