"""Run a test job's files against a store of each file's newest passing footprint.

shadow (the default) runs every file and records, for each one the store said
could be skipped, whether it really passed. enforce runs only the files whose
inputs changed, that have no passing footprint, or that an audit picks, and
reports the rest as reused. plan runs nothing and lists the files enforce would
skip, so a job's own run can score them (see bun_log.score).

Every file that runs is traced, and a passing, complete trace replaces that
file's footprint, so the store follows main one commit at a time. As with
cached-run, the store must live where the job cannot write it.
"""

from datetime import datetime, timezone
from fnmatch import fnmatchcase
import json
import os
from pathlib import Path
import random
import re
import subprocess
import tempfile
import time

from .cache import validate_audit_rate
from .engine import Repo, write_json
from .proof_index import Index, generation, invalidate, unit_path
from .shards import allocation, machine_units, shard_of, validate_run
from . import footprint, line_coverage
from . import symbols as symbol_tables
from .footprint import (
    Listings,
    compare,
    environment_changes,
    trace_units,
    unit_manifest,
    workspace,
)

MODES = ("shadow", "enforce", "plan")


def job_dir(store, job):
    if not re.fullmatch(r"[A-Za-z0-9_.-]+", job) or job in (".", ".."):
        raise ValueError("Job names use letters, digits, '.', '_' and '-'")
    return Path(store) / job


def slowest(directory, top=20, shards=1):
    """The seconds a store recorded: its slowest units, the spread, and the floor no split of whole units beats."""
    seconds = {}
    current = Index(directory)
    for path in current.paths():
        try:
            bundle = json.loads(path.read_text(encoding="utf8"))
            units = bundle["units"] if bundle.get("kind") == "lit-unit-footprints" else {}
            for name, unit in units.items():
                if not current.allows(name, path):
                    continue
                value = unit.get("seconds")
                seconds[name] = float(value) if type(value) in (int, float) else 0.0
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            continue
    names = sorted(seconds)
    total = float(sum(seconds[n] for n in names))
    ranked = sorted(names, key=lambda n: (-seconds[n], n))
    largest = seconds[ranked[0]] if ranked else 0.0
    return dict(
        job=directory.name,
        units=len(names),
        seconds=round(total, 1),
        shards=shards,
        # A shard finishes no sooner than its longest unit, however many shards there are.
        floor_seconds=round(max(largest, total / shards), 1),
        spread=[
            dict(
                under=limit,
                units=sum(1 for n in names if low <= seconds[n] and (limit is None or seconds[n] < limit)),
                seconds=round(float(sum(
                    seconds[n] for n in names
                    if low <= seconds[n] and (limit is None or seconds[n] < limit)
                )), 1),
            )
            for low, limit in ((0, 2), (2, 10), (10, 60), (60, None))
        ],
        slowest=[
            dict(unit=n, seconds=round(seconds[n], 1),
                 percent=round(100.0 * seconds[n] / total, 1) if total else 0.0)
            for n in ranked[:top]
        ],
    )


def slice_unit(bundle, name):
    """A one-unit bundle holding only what that unit's comparison needs."""
    unit = bundle["units"][name]
    return dict(
        {k: bundle[k] for k in bundle if k not in ("units", "tracked", "external",
                                                     "listing_children", "each")},
        each={name: bundle["each"][name]} if bundle.get("each") else None,
        tracked={p: bundle["tracked"][p] for p in unit["tracked"]},
        external={p: bundle["external"][p] for p in unit["external"]},
        listing_children={
            d: bundle["listing_children"][d] for d in unit["listings"]
            if d in bundle.get("listing_children", {})
        },
        units={name: unit},
    )


def stored(directory, name, epoch=None):
    if epoch is None:
        epoch = generation(directory, name)
    try:
        bundle = json.loads(unit_path(directory, name, epoch).read_text(encoding="utf8"))
    except (OSError, ValueError):
        return None
    if bundle.get("kind") != "lit-unit-footprints" or name not in bundle.get("units", {}):
        return None
    return bundle


def symbols_path(directory, oid):
    return directory / "symbols" / (oid + ".json")


def stored_symbols(directory, oid):
    try:
        return json.loads(symbols_path(directory, oid).read_text(encoding="utf8"))
    except (OSError, ValueError):
        return None


def discover_units(entries, patterns, strip):
    return sorted(
        path[len(strip):]
        for path, entry in entries.items()
        if entry[1] == "blob"
        and entry[0] != "untracked"
        and path.startswith(strip)
        and any(fnmatchcase(path, pattern) for pattern in patterns)
    )


def unit_arguments(template, name, coverage):
    """None marks only the directory argument generated for an active {lcov}."""
    args = []
    for part in template:
        if part == "{lcov}":
            if coverage:
                args.extend(["--coverage", "--coverage-reporter=lcov", None])
        else:
            args.append(part.replace("{}", name))
    return args


def recorded_invocation(bundle, name):
    """Compare the actual argument vector. Never infer generated arguments from spelling."""
    each = bundle.get("each")
    cwd = bundle.get("cwd")
    if bundle.get("command", False) is not None or not isinstance(cwd, str) or not isinstance(each, dict):
        return None
    argv = each.get(name)
    if not isinstance(argv, list) or not argv or not all(isinstance(arg, str) for arg in argv):
        return None
    argv = argv.copy()
    slots = bundle.get("lcov_slots", [])
    if not isinstance(slots, list):
        return None
    last = -1
    for i in slots:
        if (type(i) is not int or not 2 <= i < len(argv) or i <= last
                or argv[i-2:i] != ["--coverage", "--coverage-reporter=lcov"]
                or not argv[i].startswith("--coverage-dir=") or not argv[i][len("--coverage-dir="):]):
            return None
        argv[i] = None
        last = i
    return [cwd, argv]


def same_source_mode(entry, mode):
    """Function coverage can explain content changes only within the same regular file mode."""
    return entry is not None and entry[1] == "blob" and mode in ("100644", "100755") and entry[0] == mode


class Since:
    """The tree of the commit a change starts from, and what differs between it and the checkout's."""

    def __init__(self, repo, commit, after):
        self.repo, self.entries = repo, footprint.tree_map(repo, commit)
        self.listed, self.before = Listings(self.entries), touched(self.entries, after)

    def digests(self, paths):
        """{blob: its digests} of these paths as they were. No test need have recorded that version."""
        blobs = {p: self.before[p] for p in paths if self.before.get(p)}
        with tempfile.TemporaryDirectory(prefix="lit-since-") as folder:
            for path, content in zip(blobs, self.repo.blobs(list(blobs.values())) if blobs else ()):
                file = Path(folder, path)
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(content)
            tables = symbol_tables.declarations(folder, list(blobs))
        return {blobs[p]: line_coverage.digests(t) for p, t in tables.items() if t}


def touched(before, after):
    """Map changed paths to the old blob for code comparison, or None when modes differ.

    A path that came, went or changed kind also changes its parent listing."""
    out = {}
    for path in before.keys() | after.keys():
        old, new = before.get(path), after.get(path)
        if old == new or (old and new and old[1] == new[1] == "tree"):
            continue
        out[path] = old[2] if old and same_source_mode(new, old[0]) else None
        if path and (not old or not new or footprint.entry_kind(old) != footprint.entry_kind(new)):
            out.setdefault(os.path.dirname(path), None)
    return out


def plan(directory, names, commit, entries, workdir, *, allow_network, listings, env, template,
         cwd="", symbols=(), scratch=(), host=True, ignore_env=(), index=None, epochs=None, since=None):
    membership = index or Index(directory)
    listed = Listings(entries, workdir)
    decisions, kept, loaded, seen = {}, {}, {}, {}
    for name in names:
        epoch = epochs[name] if epochs is not None else generation(directory, name)
        local = not epoch or membership.rows is None
        bundle = stored(directory, name, epoch) if local and membership.allows(name) else None
        if bundle is None:
            decisions[name] = dict(reuse=False, reasons=[dict(kind="disproved" if epoch else "new")])
            continue
        # A missing observation can hide even which paths the change affected.
        if not footprint.checkout_evidence(bundle):
            decisions[name] = dict(reuse=False, reasons=[dict(kind="unchecked_index")])
            continue
        if recorded_invocation(bundle, name) != [cwd, unit_arguments(template, name, symbols)]:
            decisions[name] = dict(reuse=False, reasons=[dict(kind="invocation")])
            continue
        if not footprint.covers_ignored_environment(bundle, ignore_env):
            decisions[name] = dict(reuse=False, reasons=[dict(kind="environment_policy")])
            continue
        reasons, _ = compare(
            unit_manifest(bundle, name), commit, entries, host=host,
            allow_network=allow_network, workdir=workdir, listed=listed,
            listings=listings, seen=seen,
        )
        since_only = []
        if since is not None:
            # A record newer than since can already hold what the change says. Then only since differs from it.
            other, _ = compare(unit_manifest(bundle, name), commit, since.entries, allow_network=True,
                               listed=since.listed, listings=listings)
            since_only = [r for r in other if r.get("path") in since.before and r not in reasons]
        reasons += environment_changes(bundle, env, ignore_env)
        if sorted(bundle.get("scratch") or ()) != sorted(scratch):
            reasons.append(dict(kind="scratch", before=bundle.get("scratch") or [], now=sorted(scratch)))
        # Never infer inclusive coverage from a newer blob table in a shared store.
        unit = bundle["units"][name]
        kept[name] = {
            path: (bundle["tracked"][path][1], ran)
            for path, ran in (unit.get("symbols") or {}).items()
            if unit.get("symbol_coverage") == line_coverage.FORMAT
            and "" in ran and line_coverage.BINDINGS in ran and path in bundle["tracked"]
            and same_source_mode(entries.get(path), bundle["tracked"][path][0])
        }
        loaded[name] = set(bundle["tracked"]) | set(bundle.get("untracked") or ())
        decisions[name] = dict(
            reasons=reasons,
            since_only=since_only,
            prior_commit=bundle["commit"],
            prior_seconds=bundle["units"][name]["seconds"] or 0,
        )
    # Per-function records: a changed file a unit read can still leave it reusable
    # when none of the functions it ran changed (see symbols.py). Parse each file once.
    wanted = sorted({
        r["path"] for n, d in decisions.items() if n in kept for r in d["reasons"] + d["since_only"]
        if r["kind"] == "changed" and r.get("path") in kept[n]
    })
    current = symbol_tables.declarations(workdir, wanted) if wanted else {}
    parsed = dict(current)
    current = {p: line_coverage.with_bindings(t) for p, t in current.items()}
    exists = lambda path: (entries.get(path) or (None, None))[1] == "blob"
    versions = since.digests(wanted) if since is not None else {}

    def same_code(name, reason, oid=None):
        """Whether the functions the unit ran in a changed file are the same in a stored version (by
        default the recorded one) and in the checkout."""
        path = reason.get("path")
        record = kept[name].get(path) if reason["kind"] == "changed" else None
        if not record:
            return False
        oid = oid or record[0]
        if oid not in versions:
            versions[oid] = stored_symbols(directory, oid)
        previous = versions[oid]
        return bool(
            previous and all(symbol in previous for symbol in record[1])
            and symbol_tables.unaffected(
                previous, record[1], current.get(path),
                symbol_tables.Modules(workdir, exists, loaded[name], parsed).ask(path))
        )

    for name, d in decisions.items():
        if "reuse" in d:
            continue
        reasons = []
        for r in d["reasons"]:
            if same_code(name, r):
                d.setdefault("unchanged_functions", []).append(r["path"])
            else:
                reasons.append(r)
        d["reuse"] = not reasons
        since_only = d.pop("since_only")
        if since is not None:
            # What differs from the record but not from since is not this change's doing. A unit whose
            # record still holds passes with the change, so nothing in it can be affected.
            d["affected"] = [] if d["reuse"] else [
                r for r in d["reasons"] + since_only
                if r.get("path") in since.before
                and not (since.before[r["path"]] and same_code(name, r, since.before[r["path"]]))
            ][:10]
        d["reasons"] = reasons[:10]
    if since is not None:
        for d in decisions.values():
            # Without a usable record nothing says what the unit reads.
            d.setdefault("affected", list(d["reasons"]))
    return decisions


def starved(decisions, floor=10):
    """True when most files have records yet none can be reused: a sign that
    something every record shares, such as an environment variable, changed,
    and the run quietly fell back to running everything."""
    if len(decisions) < floor or any(d["reuse"] for d in decisions.values()):
        return False
    recorded = sum(
        1 for d in decisions.values() if not any(r["kind"] == "new" for r in d["reasons"])
    )
    return recorded * 2 >= len(decisions)


def cached_units(
    workdir,
    job,
    store,
    template,
    *,
    names=None,
    discover=None,
    strip="",
    cwd="",
    mode="shadow",
    allow_network=False,
    listings="names",
    audit_rate=0.0,
    ignore_env=(),
    log=None,
    rng=None,
    shard=0,
    shards=1,
    pinned=(),
    symbols=(),
    scratch=(),
    batch=None,
    batch_report=None,
    proofs=(),
    audit_book=None,
    host=True,
    shard_run=None,
    partition=None,
    partition_groups=None,
    affected_by=None,
):
    """partition: optional one-based (index, count) selecting a group from
    partition_groups, a list of unit lists covering the full suite once.
    Workers sharing one store use shard and shards inside that group.

    affected_by: a commit, in plan mode. Also name the units that the changes
    from it to HEAD could affect, whatever else differs from their records: the
    files those changes touch and a record read (a function the unit ran, where
    the record knows that), and every unit without a usable record. A pull
    request can run just these before anything else. It proves nothing about the
    others: they may fail on what the branch changed since their records.

    proofs: further stores, such as the one a pull request's own CI left at
    its head. A file whose inputs here match its record in any of them, not only
    in store, counts as passing, so a merge of two sides that each passed runs
    only the files that read changes from both. A store a pull request wrote is
    only as trustworthy as that pull request's own CI verdict.

    audit_book: a file of each proof signer's audit record (proof.Book). A file
    reused from a proof whose store names its signers (proof take writes that)
    is rerun at the highest of those signers' shares and audit_rate in enforce
    mode. Update each signer once for this invocation. Any wrong result resets
    that signer's clean streak and drops their earlier proofs, regardless of
    the order of the files.

    host: compare files outside the checkout too. Off when the check runs on a
    machine unlike the one that recorded, as a merge queue's proof does.

    batch: a command that runs many files in one process, where the part
    holding {} repeats once per file. In enforce mode the files that must run go
    through it once, untraced, so they share one process as a plain test run
    does. Only if it fails do they run one by one, traced, so each failure has
    its own record of what it read (for blame). Files run in a batch write no
    record: records a merge group writes are not saved anyway, and main's
    refresh traces every file.

    batch_report: "bun" can narrow a failed batch's traced retry only when
    its final summary accounts for the batch and its failures can be named.
    Reject a successful batch whose reported file count contradicts the request.
    "bun-github" also requires complete per-file log groups and passing totals.

    scratch: untracked directories of runtime data, such as a server's data
    folder, whose contents are never inputs (see footprint.trace_units).

    symbols: path patterns whose JS/TS files get per-function records. The
    template's "{lcov}" part becomes bun's lcov coverage arguments when symbols
    is set, and is dropped otherwise."""
    validate_audit_rate(audit_rate)
    if mode not in MODES:
        raise ValueError("mode is shadow, enforce or plan")
    if affected_by is not None and mode != "plan":
        raise ValueError("Only plan names the units that a change affects")
    if (partition is None) != (partition_groups is None):
        raise ValueError("Give --partition and --partition-file together")
    if partition is not None and mode not in ("shadow", "enforce"):
        raise ValueError("Partitions require shadow or enforce mode")
    if shard_run is not None:
        validate_run(shard_run, mode)
    if shard_run is not None or partition is not None:
        if batch and not any("{}" in part for part in batch):
            raise ValueError("A shard run needs {} in the batch command")
    if not any("{}" in part for part in template):
        raise ValueError("The unit command needs {} where the unit name goes")
    workdir = Path(workdir).resolve()
    repo = Repo(workdir)
    commit = repo.out("rev-parse", "HEAD")
    # Seeded by the commit, so every shard of one run audits the same files.
    rng = rng or random.Random(commit).random
    keep_empty = [d.strip("/") for d in scratch]
    directory = job_dir(store, job)
    started = datetime.now(timezone.utc)
    digests = Path(store) / "digests.json"
    try:
        footprint.DIGESTS.update(json.loads(digests.read_text(encoding="utf8")))
    except (OSError, ValueError):
        pass
    entries = workspace(repo, commit, workdir)
    if names is None:
        names = discover_units(entries, discover or [], strip)
    if shards > 1 or shard_run is not None or partition is not None:
        names = sorted(set(names))
    population = names
    if partition is not None:
        names, partition_plan = machine_units(population, partition_groups, partition)
    env = dict(os.environ)
    since = None
    if affected_by is not None:
        affected_by = repo.out("rev-parse", "--verify", "--end-of-options", affected_by + "^{commit}")
        since = Since(repo, affected_by, footprint.tree_map(repo, commit))
    # Membership, audit sampling and late-writer checks use one observation.
    book = None
    if audit_book is not None:
        from .proof import Book
        book = Book.load(audit_book)
    primary = Index(directory, book)
    epochs = {n: generation(directory, n) for n in names}
    decisions = plan(
        directory, names, commit, entries, workdir,
        epochs=epochs, index=primary,
        template=template, cwd=cwd, symbols=symbols,
        allow_network=allow_network, listings=listings, env=env, host=host,
        scratch=keep_empty, ignore_env=ignore_env, since=since,
    )
    vouched = {}
    if book is not None and primary.rows:
        vouched = {n: primary.rows[n] for n in names if n in primary.rows}
    for other in proofs:
        waiting = [n for n in names if not epochs[n] and not decisions[n]["reuse"]]
        if not waiting:
            break
        other_dir = job_dir(other, job)
        current = Index(other_dir, book)
        found = plan(
            other_dir, waiting, commit, entries, workdir, index=current,
            template=template, cwd=cwd, symbols=symbols,
            allow_network=allow_network, listings=listings, env=env, host=host,
            scratch=keep_empty, ignore_env=ignore_env, since=since,
        )
        for n in waiting:
            if found[n]["reuse"]:
                decisions[n] = dict(found[n], proof=str(other))
                if audit_book is not None:
                    vouched[n] = current.signers(n)
    for n in names:
        if decisions[n]["reuse"] and generation(directory, n) != epochs[n]:
            decisions[n] = dict(reuse=False, reasons=[dict(kind="disproved")])
            if since is not None:
                decisions[n]["affected"] = list(decisions[n]["reasons"])
            vouched.pop(n, None)

    def rate(n):
        if vouched.get(n):
            return max([audit_rate] + [book.share(s) for s in vouched[n]])
        return audit_rate

    # A new hit on an earlier unit must not shift another worker's audit draw.
    audited = set()
    # Keep every unit's original draw across independent stores, even when
    # there is just one local worker. Never plan or trace another group's units.
    for n in (population if partition is not None else decisions):
        if n in decisions and decisions[n]["reuse"]:
            if rng() < rate(n):
                audited.add(n)
        elif shards > 1 or partition is not None:
            rng()
    if mode == "shadow":
        to_run = list(names)
    elif mode == "plan":
        to_run, audited = [], set()
    else:
        to_run = [n for n in names if not decisions[n]["reuse"] or n in audited]
    shard_plan = None
    if (shards > 1 and mode != "plan") or shard_run is not None:
        to_run, shard_plan, skipped = allocation(
            directory, commit, mode, decisions, to_run, shard, shards, pinned,
        )
    run_here = set(to_run)
    batched = None
    named = None
    if batch and mode == "enforce" and to_run:
        batched = run_batch(batch, sorted(to_run), workdir / cwd, env, log)
        passed = batched["exit_code"] == 0
        named = batch_failures(batch_report, batched.pop("output"), to_run, passed=passed)
        if passed:
            to_run = []
        elif named:
            to_run = sorted(named)

    def disprove(name):
        # A later trace or coverage pass may never finish. Retire this
        # prediction before starting any more work, even in shadow mode.
        if not decisions[name]["reuse"]:
            return
        invalidate(directory, name)
        if book is not None and mode == "enforce" and name in audited and vouched.get(name):
            failures = {}
            for signer in vouched[name]:
                failures.setdefault(signer, dict(ok=0, wrong=0))["wrong"] += 1
            book.commit_audits(audit_book, failures)

    with tempfile.TemporaryDirectory(prefix="lit-coverage-") as scratch:
        coverage = {}
        each = {}
        slots = []
        for i, n in enumerate(to_run):
            argv = unit_arguments(template, n, symbols)
            if i == 0:
                slots = [j for j, arg in enumerate(argv) if arg is None]
            if slots:
                report_dir = Path(scratch) / str(i)
                coverage[n] = str(report_dir / "lcov.info")
                for j in slots:
                    argv[j] = f"--coverage-dir={report_dir}"
            each[n] = argv
        single_opens = {}
        bundle = (
            trace_units(repo, commit, each=each, cwd=cwd, log=log,
                        ignore_env=ignore_env, workdir=workdir, scratch=keep_empty,
                        on_failure=disprove, single_opens=single_opens if symbols else None)
            if each else None
        )
        ran = bundle["units"] if bundle else {}
        unsound = sorted(n for n in ran if decisions[n]["reuse"] and ran[n]["exit_code"] != 0)
        if slots:
            bundle["lcov_slots"] = slots
        if symbols and ran:
            records, tables = line_coverage.unit_records(
                workdir, cwd, ran, coverage, symbols, bundle["tracked"], single_opens
            )
            for name, kept in records.items():
                ran[name]["symbols"] = kept
                ran[name]["symbol_coverage"] = line_coverage.FORMAT
            for oid, table in tables.items():
                if not symbols_path(directory, oid).exists():
                    write_json(symbols_path(directory, oid), table)
    for name, unit in ran.items():
        if unit["exit_code"] == 0 and not unit["incomplete"]:
            write_json(unit_path(directory, name, epochs[name]), slice_unit(bundle, name))
    failed = sorted(n for n, u in ran.items() if u["exit_code"] != 0)
    checked = {}
    if book is not None and mode == "enforce":
        for n in sorted(audited & set(vouched) & run_here):
            if n in ran:
                ok = ran[n]["exit_code"] == 0
            else:
                ok = batched is not None and (batched["exit_code"] == 0 or bool(named))
            for signer in vouched[n]:
                checked.setdefault(signer, dict(ok=0, wrong=0))["ok" if ok else "wrong"] += 1
        # Failed signers were reset during tracing. Keep their full counts
        # in the receipt, without double counting or restoring clean credit.
        clean = {s: counts for s, counts in checked.items() if not counts["wrong"]}
        if clean:
            book.commit_audits(audit_book, clean)
    predicted = [n for n in names if decisions[n]["reuse"]]
    # Only an unsharded shadow run measures the whole prediction. An audit
    # sample or one worker's traces cannot stand in for the suite.
    measured = mode == "shadow" and shards == 1 and partition is None and all(
        ran.get(n, {}).get("seconds") is not None for n in predicted
    )
    row = dict(
        job=directory.name,
        mode=mode,
        shard=f"{shard + 1}/{shards}",
        commit=commit,
        started=started.isoformat(),
        units=len(names),
        predicted_reusable=len(predicted),
        ran=len(batched["units"]) if batched else len(ran),
        batch=None if batched is None else dict(
            files=len(batched["units"]), seconds=batched["seconds"],
            exit_code=batched["exit_code"], traced_after=bool(to_run), traced=len(to_run),
        ),
        reused=0 if mode != "enforce" else len(predicted) - len(audited & set(predicted)),
        audited=len(audited),
        failed=failed[:200],
        unsound=unsound,
        seconds_ran=round(
            sum(u["seconds"] or 0 for u in ran.values())
            + (batched["seconds"] if batched else 0), 1,
        ),
        seconds_predicted_reusable=round(
            sum(ran[n]["seconds"] if measured else decisions[n]["prior_seconds"] for n in predicted),
            1,
        ),
        first_reasons=_tally(decisions),
        reusable_by_function=sum(
            1 for d in decisions.values() if d["reuse"] and d.get("unchanged_functions")
        ),
        reusable_by_proof=sum(1 for d in decisions.values() if d["reuse"] and d.get("proof")),
        signer_audits=checked,
        starved=starved(decisions),
        exit_code=1 if failed else 0,
    )
    # What each failing file read, so blame.py can name the change it saw.
    failed_reads = {
        n: dict(
            tracked=ran[n]["tracked"],
            listings=sorted(ran[n].get("listings") or ()),
            absent=ran[n].get("absent") or [],
            incomplete=ran[n].get("incomplete") or [],
        )
        for n in failed
    }
    # Files that passed but saved no record, and why: the next run cannot reuse them.
    unrecorded = {
        n: dict(
            incomplete=u["incomplete"],
            unknown=(u.get("unknown") or [])[:10],
            rewritten=(u.get("rewritten") or [])[:10],
            unresolved=(u.get("unresolved") or [])[:10],
        )
        for n, u in sorted(ran.items())
        if u["exit_code"] == 0 and u["incomplete"]
    }
    if partition is not None:
        row.update(partition=f"{partition[0]}/{partition[1]}", partition_plan=partition_plan,
                   population=len(population))
    if shard_plan is not None:
        row["shard_plan"] = shard_plan
        row["shard_reused"] = len(skipped)
    ledger = directory / "ledger.jsonl"
    ledger.parent.mkdir(parents=True, exist_ok=True)
    with ledger.open("a", encoding="utf8") as f:
        f.write(json.dumps(row, sort_keys=True) + "\n")
    write_json(digests, dict(list(footprint.DIGESTS.items())[-200000:]))
    if shard_run is not None:
        executed = batched["units"] if batched is not None else ran
        row.update(shard_run=shard_run, shard_executed=sorted(executed), shard_skipped=skipped)
    if since is not None:
        affected = {n: d.pop("affected") for n, d in decisions.items()}
        row.update(affected_by=affected_by, affected={n: r for n, r in affected.items() if r})
    return dict(
        row,
        # A retry consumes the full failure set. Only history samples names.
        failed=failed,
        reusable=predicted,
        failed_reads=failed_reads,
        unrecorded=unrecorded,
        decisions={n: d for n, d in decisions.items() if not d["reuse"]},
    )


def run_batch(template, units, cwd, env, log):
    argv = []
    for part in template:
        argv += [part.replace("{}", n) for n in units] if "{}" in part else [part]
    clock = time.monotonic()
    with tempfile.TemporaryFile() as out:
        code = subprocess.run(argv, cwd=cwd, env=env, stdout=out, stderr=subprocess.STDOUT).returncode
        out.seek(0)
        output = out.read()
    if log:
        with open(log, "ab") as f:
            f.write(output)
    return dict(units=units, exit_code=code, seconds=round(time.monotonic() - clock, 3),
                output=output.decode("utf8", errors="replace"))


BUN_SUMMARY = re.compile(r"(?m)^Ran [0-9]+ tests? across ([0-9]+) files?\.(?: [^\n]*)?\r?$")


def github_batch_complete(output, units, passed):
    """Check Bun's Actions groups in the order run_batch actually dispatched."""
    remaining = iter(sorted(units))
    inside = False
    totals = {}
    for raw in output.split("\n"):
        line = raw.removesuffix("\r")
        if line.startswith("::group::"):
            path = line[len("::group::"):-1].removeprefix("./")
            if inside or totals or not line.endswith(":") or path != next(remaining, None):
                return False
            inside = True
        elif line == "::endgroup::":
            if not inside:
                return False
            inside = False
        elif passed and line.startswith(("(fail)", "# Unhandled error")):
            return False
        elif passed and not inside:
            count, _, key = line.lstrip(" ").partition(" ")
            if key in ("pass", "skip", "todo", "fail"):
                if key in totals or not re.fullmatch("[0-9]{1,9}", count):
                    return False
                totals[key] = int(count)
    if inside or next(remaining, None) is not None:
        return False
    if not passed:
        return True
    last = output.rsplit("\n", 1)[-1]
    return ("pass" in totals and totals.get("fail") == 0
            and BUN_SUMMARY.fullmatch(last) is not None
            and last.split(" ", 2)[1] == str(sum(totals.values())))


def batch_failures(report, output, units, *, passed=False):
    """Validate reported file totals and return a safe subset to retry, if any."""
    if report not in ("bun", "bun-github"):
        return None
    # Bun can print a summary after an early stop, or exit zero after ignoring
    # an absent file. Compare with this dispatch, not the whole job.
    output = output.rstrip()
    if report == "bun-github" and not github_batch_complete(output, units, passed):
        if passed:
            raise ValueError("Incomplete or inconsistent Bun GitHub Actions batch report")
        return None
    summaries = BUN_SUMMARY.finditer(output)
    summary = next(summaries, None)
    if summary is None:
        return None
    if summary[1] != str(len(units)) or next(summaries, None) is not None:
        if passed:
            raise ValueError("Bun batch summary does not match the requested files")
        return None
    if passed or summary.end() != len(output):
        return None
    from .bun_log import failed_files, recognizes
    # A header the parser misses can attach a failure to the preceding file.
    if not all(recognizes(name) for name in units):
        return None
    named = failed_files(output)
    return named if named and named <= set(units) else None


def _tally(decisions):
    counts = {}
    for d in decisions.values():
        kind = "reusable" if d["reuse"] else d["reasons"][0]["kind"]
        counts[kind] = counts.get(kind, 0) + 1
    return dict(sorted(counts.items()))
