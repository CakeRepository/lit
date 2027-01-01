"""Coordinate source PRs before native GitHub queue admission, using leased Git refs."""

import argparse
from collections import OrderedDict
from datetime import datetime, timezone
import json
import math
from pathlib import Path
import re
import subprocess
import tempfile
import time
import zipfile

from . import github
from .blame import changed_paths, group_failures, verdict
from .inputs import verified_changes
from .intake_audit import audit
from .proposal import create_pull, prior_pulls
from .engine import Engine, Repo, write_json
from .intake_guard import (
    Air,
    Ineligible,
    SourceResolution,
    at_work,
    aboard,
    awaiting_check,
    boards,
    batch_name,
    checks_in_the_air,
    eligibility,
    failed_queue_check,
    graphql,
    listed_checks,
    lost_check,
    manifest,
    pin_ref,
    reject_ref,
    pull,
    pull_many,
    settle,
    trusted_status,
    unfinished_runs,
    verify_sources,
)


def ready_for_review(repository, number):
    """Take a PR out of draft; GitHub offers this only through GraphQL."""
    node = github.rest("GET", f"repos/{repository}/pulls/{number}")["node_id"]
    github.graphql(
        "mutation($id:ID!){markPullRequestReadyForReview(input:{pullRequestId:$id}){clientMutationId}}",
        dict(id=node),
    )


def enqueue(pr, head):
    return graphql(
        """mutation($pr:ID!,$head:GitObjectID!){enqueuePullRequest(input:{
          pullRequestId:$pr,expectedHeadOid:$head}){mergeQueueEntry{position}}}""",
        dict(pr=pr, head=head),
    )


def disable_auto_merge(pr_id):
    return graphql(
        """mutation($pr:ID!){disablePullRequestAutoMerge(input:{pullRequestId:$pr}){clientMutationId}}""",
        dict(pr=pr_id),
    )


TAKEOVER_NOTE = (
    "lit turned off auto-merge on this PR because it carries the `{label}` label. "
    "lit will batch it with other ready PRs and merge it through the merge queue. "
    "To merge it on its own instead, remove the label before turning auto-merge back on."
)


# The label lit puts on a PR it sends back, and takes off when a new push readmits it.
RETURNED = "lit-returned"
NAMED_TESTS = 10


def returned_note(batch, base, head, check, tests, flight=False):
    """The comment that sends a failed source back to its author. With the flight board on, it
    opens with a kind line that calls the return a go-around."""
    check = f"`{check}`" if check else "a required check; see the batch's checks"
    if tests:
        named = ", ".join(f"`{t}`" for t in tests[:NAMED_TESTS])
        if len(tests) > NAMED_TESTS:
            named += f" and {len(tests) - NAMED_TESTS} more"
    else:
        named = "lit found no test receipts; see the batch's checks"
    go_around = (
        f"Go-around: batch #{batch} could not land with this PR aboard, so it is circling back to you. "
        "Nothing is lost; the details below say what failed and what to fix.\n\n"
        if flight else ""
    )
    return (
        f"{go_around}lit sent this PR back. Batch #{batch} failed with this PR in it, and lit keeps this head "
        "out of its batches until you push a fix.\n\n"
        f"- Main commit it failed against: `{base}`\n"
        f"- This PR's head: `{head}`\n"
        f"- Failed check: {check}\n"
        f"- Failing tests: {named}\n\n"
        "Push a fix to this branch and lit takes the PR back on its next pass and removes the "
        f"`{RETURNED}` label.\n"
    )


def duration(seconds):
    """Seconds up to two minutes, minutes and seconds above."""
    return f"{seconds}s" if seconds <= 120 else f"{seconds // 60} min {seconds % 60} s"


def landed_note(flight, branch, others, from_intake):
    """The note a source gets when its flight lands. `others` counts the other PRs aboard, never
    names them: a PR number in a comment links the PR it names."""
    crew = "flying solo" if not others else f"with {others} other PR{'s' if others != 1 else ''}"
    note = f"Wheels down. {flight} landed on `{branch}` {crew}."
    if from_intake is not None:
        note += f"\n\nIntake to landed: {duration(from_intake)}."
    return note + "\n"


def log_round(record, end, landed):
    if not end:
        return
    def elapsed(start):
        try:
            delta = (datetime.fromisoformat(end) - datetime.fromisoformat(start)).total_seconds()
            return int(delta) if delta >= 0 else None
        except (TypeError, ValueError):
            return None
    if (t := elapsed(record.get("started"))) is not None:
        print(f"Round duration: {t}s", flush=True)
    if landed:
        for pr, stamp in sorted(record.get("source_green_at", {}).items()):
            if (t := elapsed(stamp)) is not None:
                print(f"Source #{pr} checks-to-main: {t}s", flush=True)


def now():
    return datetime.now(timezone.utc).isoformat()


# The most batch time a lone PR may throw away by landing first, in PR-seconds: the seconds the batch
# has flown times the other PRs aboard it.
OVERTAKE_LOSS = 1200


# Artifacts of a trusted run that can hold cached-units receipts (validate.yml uploads artifacts/validation/).
RECEIPT_ARTIFACTS = ("validation-timings-*", "lit-*")


def run_receipts(repository, run_id, directory, patterns=RECEIPT_ARTIFACTS):
    """cached-units receipts with failed test files among a run's artifacts (none if it kept none)."""
    try:
        github.download_artifacts(repository, run_id, directory, patterns)
    except (github.GitHubError, OSError, zipfile.BadZipFile):
        return {}
    reports = []
    for path in sorted(Path(directory).rglob("*.json")):
        try:
            data = json.loads(path.read_text(encoding="utf8"))
        except (OSError, ValueError):
            continue
        if isinstance(data, dict) and isinstance(data.get("failed_reads"), dict) and "job" in data:
            reports.append(data["failed_reads"])
    return group_failures(reports)


def queue_runs(rows, branch, number, group=None):
    """Ids of the completed runs of batch #number's newest merge group, oldest first.

    A batch that fails in the merge queue keeps its fast PR status, and the
    run behind that status never ran the full suites, so the receipts of the
    failing tests are only among the merge-group runs."""
    prefix = f"gh-readonly-queue/{branch}/pr-{number}-"
    done = [
        r for r in rows
        if str(r.get("head_branch") or "").startswith(prefix) and (
            r.get("head_sha") == group and r.get("run_attempt") == 1
            if group is not None else r.get("status") == "completed"
        )
    ]
    if not done:
        return []
    newest = max(done, key=lambda r: (str(r.get("created_at") or ""), int(r["id"])))["head_sha"]
    return [str(i) for i in sorted(int(r["id"]) for r in done if r.get("head_sha") == newest)]


def member_changes(repo, record):
    """{source number: paths its own step of the batch chain changed}, or None if the chain is not one step per member."""
    rows = repo.out(
        "rev-list", "--first-parent", "--reverse", "--parents", record["base"] + ".." + record["tip"]
    )
    steps = [line.split() for line in rows.splitlines()]
    if len(steps) != len(record["members"]) or any(len(s) < 2 for s in steps):
        return None
    return {
        str(n): changed_paths(repo.path, step[1], step[0])
        for (n, _), step in zip(record["members"], steps)
    }


def pool(groups, limit=None):
    """The members of `groups` as one round, or as rounds of at most `limit` once the cause that
    kept them apart has left: a member is not repeated, and the order is kept."""
    seen, flat = set(), []
    for group in groups:
        for n, head in group:
            if n not in seen:
                seen.add(n)
                flat.append([n, head])
    size = max(1, limit or len(flat))
    return [flat[i:i + size] for i in range(0, len(flat), size)]


def split_failed(members, remaining, failed, changes, limit=None):
    """(sources to send back, groups to retry, why) for a failed combined run.

    With the failing test files' reads (cached-units receipts) and each member's
    changed paths, blame sends back every source that is the only one a failing
    file could have seen, halves the sources still in doubt, and clears the rest:
    they leave isolation and board the next ordinary batch. Once a source is sent
    back, the groups earlier failures left retry as one round (at most `limit`),
    since that source may be what split them. Without receipts, or when a failing
    file saw no member's change, the batch is halved as before."""
    by_id = {str(n): [n, head] for n, head in members}
    mid = len(members) // 2
    halves = ([members[:mid], members[mid:], *remaining], "no receipts or chain: halving")
    if not failed or not changes:
        return [], *halves
    result = verdict(failed, changes)
    if result["action"] not in ("eject", "bisect"):
        return [], *halves[:1], f"blame: {result['action']}, halving"
    remove = [by_id[c] for c in result["eject"]]
    doubt = [by_id[c] for c in result["bisect"]]
    keep = [by_id[c] for c in result["keep"]]
    half = max(1, len(doubt) // 2)
    groups = [g for g in (doubt[:half], doubt[half:]) if g]
    groups += pool(remaining, limit) if remove else list(remaining)
    listed = lambda group: ", ".join(f"#{n}" for n, _ in group)
    why = [
        *([f"blame names {listed(remove)}"] if remove else []),
        *([f"blame suspects {listed(doubt)}"] if doubt else []),
        *([f"clears {listed(keep)} for the next batch"] if keep else []),
    ]
    return remove, groups, "; ".join(why)


def decided(members, pending):
    """How many of `members` a split decided: those it sent back or cleared, not those still
    in a group that retries."""
    waiting = {n for group in pending for n, _ in group}
    return sum(1 for n, _ in members if n not in waiting)


# Before any batch has finished, assume about one ready PR in fifty is red (a first batch of 32).
PRIOR_RED, PRIOR_TESTED = 0.1, 5.0
MAX_AUTO_BATCH = 128


def red_share(red):
    """Recent share of ready PRs that came back red, from decayed [returned, tested] counts."""
    returned, tested = red or (0.0, 0.0)
    return (returned + PRIOR_RED) / (tested + PRIOR_TESTED)


def group_size(red):
    """How many ready PRs one batch should hold, by Hwang's binary splitting.

    With a share p of ready PRs red, a group of 2^a with a = floor(log2((1 - p) / p))
    is about as large as a group can be before a red result, and the halving it starts,
    costs more runs than the extra PRs save: one in ten red gives batches of 8, one in
    a hundred gives 64."""
    p = min(0.5, max(1 / (2 * MAX_AUTO_BATCH), red_share(red)))
    return max(1, min(MAX_AUTO_BATCH, 2 ** math.floor(math.log2((1 - p) / p))))


def counted(record, returned, tested, keep=0.8):
    """`record` with `returned` red PRs out of `tested` finished ones added to its red counts.

    A PR counts when it lands or goes back to its author, and when blame clears it in a
    red batch (it was tested there and its failure was someone else's). Older counts fade
    by `keep` per finished batch, so the size follows the swarm's current red share.
    A split that sends nobody back finishes no PR and changes nothing."""
    if not tested:
        return record
    old_returned, old_tested = record.get("red") or (0.0, 0.0)
    red = [round(old_returned * keep + returned, 4), round(old_tested * keep + tested, 4)]
    return dict(record, red=red)


def limit_note(max_batch, record):
    """What the plan line says about the size limit, and where it came from."""
    if max_batch == "auto":
        red = record.get("red")
        return f"auto limit {group_size(red)} from a recent red share of {red_share(red):.2f}"
    return f"max-batch {max_batch}" if max_batch else "no batch limit"


def batch_limit(max_batch, record):
    """The most ready PRs a fresh batch takes: None (all of them), a fixed number, or sized by red share."""
    if max_batch == "auto":
        return group_size(record.get("red"))
    return max_batch


STACK_RED_LIMIT = 0.25
STALLED = 3600  # a batch that shows no check beginning or ending for this long may never finish
LONGEST = 23_400  # nothing on one of GitHub's own runners takes longer


def flight_red(record):
    """How likely the flight in the air is to go red: one or more of its sources is red."""
    return 1 - (1 - red_share(record.get("red"))) ** len(record.get("members", ()))


def stack_depth_for(stack_depth, record):
    """Flights that may be stacked behind the one in the air: 0 or 1. `auto` stacks only while the
    flight in the air is at most STACK_RED_LIMIT likely to go red; `plan` never cuts."""
    if stack_depth == "auto":
        return 1 if flight_red(record) <= STACK_RED_LIMIT else 0
    return 1 if stack_depth == 1 else 0


class UncertainPush(Exception):
    """Stop both lanes. The target may have moved even if the push returned an error."""

    def __init__(self):
        super().__init__("Direct push outcome uncertain. Stopping before queue fallback. "
                         "Re-read the intake on the next pass.")


class DirectPushRefused(RuntimeError):
    """The server rejected the target and the old refs are still present."""


def observed_direct_push(edits, target, report, observed):
    """True for the full post-state, False for a confirmed branch refusal."""
    change = next(((old, new) for ref, old, new in edits if ref == target), None)
    if not change or not change[0] or change[0] == change[1] or not change[1] or not observed.endswith(b"\n"):
        raise UncertainPush()

    # Compare all lines, including duplicates. A deleted pin must be absent.
    rows = sorted(observed.splitlines())

    def matches(index):
        return rows == sorted(f"{edit[index]}\t{edit[0]}".encode() for edit in edits if edit[index])

    if matches(2):
        return True
    # Seeing the old refs alone doesn't rule out an update still in flight.
    spec = f"\t{change[1]}:{target}\t".encode()
    results = [line for line in report.splitlines() if spec in line]
    if matches(1) and len(results) == 1 and results[0].startswith(b"!" + spec + b"[remote rejected]"):
        return False
    raise UncertainPush()


def refusal(said):
    """The line of a refused push that says why: what the remote said, else git's rejection line."""
    said = said.removeprefix("git push:")
    lines = [line.strip() for line in said.splitlines()]
    remote = next(
        (l[len("remote:"):].strip() for l in lines if l.startswith("remote:") and l[len("remote:"):].strip()),
        None,
    )
    line = remote or next((l for l in lines if "rejected]" in l), None)
    line = line or next((l for l in reversed(lines) if l), "")
    return line[:200]


def direct_overlap(branch, footprints, extra):
    """Why a batch can't land directly, or None when its members' own checks cover it.

    Each footprint is (number, own, drift, differ): the files the member changed, the files
    the branch changed since the member's base, and the files where the member head and the
    batch tip differ. `extra` lists what the tip changes on the base."""
    seen = {}
    for number, own, drift, differ in footprints:
        drift, differ = set(drift), set(differ)
        for path in own:
            if path in drift:
                return f"#{number} and {branch} both changed {path}"
            if path in seen:
                return f"#{seen[path]} and #{number} both changed {path}"
            seen[path] = number
            if path in differ:
                return f"the batch does not keep #{number}'s {path}"
    return next((f"the batch changes {p} outside its PRs" for p in extra if p not in seen), None)


class Intake:
    def __init__(
        self, repository, branch, context, repo, *, original_prs_only=False, max_batch=None,
        direct_context=None, boarding=0, flight_board=True, flight_notes=False, stack_depth=0,
        exact=False, freshen=False, early=False,
    ):
        if not re.fullmatch(r"[\w.-]+/[\w.-]+", repository):
            raise ValueError("Invalid GitHub repository")
        self.repo = repo
        self.original_prs_only = original_prs_only
        self.max_batch = max_batch
        self.direct_context = direct_context
        # --direct-drift none: a direct landing puts on the branch only the exact tree its one PR
        # passed the direct context with, so nothing the branch gained since goes untested.
        self.exact = exact
        # --freshen: a tick brings labelled PRs whose required check has not passed yet up to date.
        self.freshen = freshen
        # --early-boarding: a batch may take a PR while its required check still runs, and lands when both have passed.
        self.early = early
        # Seconds a lone ready PR waits for others still running the required check (0 is off).
        self.boarding = boarding
        self.flight_board = flight_board  # departures-board log lines
        self.group_seen = False  # the flight in the air has a protected group
        self.flying = None  # the PR of the flight in the air
        self.flight_notes = flight_notes  # comments on landed and returned PRs
        # Flights stacked behind the one in the air: 0 off, 1 one successor, "auto" 1 while red is rare.
        self.stack_depth = stack_depth
        self.scan = None  # Only a tick claims flights on the strength of a label.
        self.scout = False  # a tick sets it so `register` notes PRs whose required check is running
        self.pending = []
        self.boarding_hold = False
        self.peer = None  # the other lane's record while this lane advances
        self.repository, self.branch, self.context = repository, branch, context
        self.url = "https://github.com/" + repository + ".git"
        self.target = "refs/heads/" + branch
        self.active = "refs/heads/lit/active/" + branch
        self.preview = None
        self.last_wait = None
        self.manifest_cache = OrderedDict()
        repo.run("check-ref-format", self.active)

    def refs(self):
        output = self.repo.out(
            "ls-remote",
            "--heads",
            self.url,
            self.target,
            self.active,
            "refs/heads/lit/parallel/" + self.branch,
            "refs/heads/lit/ready/*",
            "refs/heads/lit/rejected/*",
            "refs/heads/lit/prior-rejections/*",
        )
        return {ref: oid for oid, ref in (line.split() for line in output.splitlines())}

    def push_args(self, edits):
        # Each (ref, expected old value, new value) is part of one CAS transaction.
        leases = [f"--force-with-lease={ref}:{old}" for ref, old, _ in edits]
        specs = [f"{new}:{ref}" for ref, _, new in edits]
        return [*leases, self.url, *specs]

    def push(self, edits):
        self.repo.run("push", "--atomic", *self.push_args(edits))

    def push_direct(self, edits):
        """An observed result doesn't tell us who landed it. Don't post duplicate notes."""
        try:
            result = self.repo.run("push", "--atomic", "--porcelain", *self.push_args(edits),
                                   check=False, env={"LC_ALL": "C"})
            if result.returncode == 0:
                return True
            refs = self.repo.run("ls-remote", "--refs", "--exit-code", self.url,
                                 *(ref for ref, _, _ in edits))
        except (RuntimeError, OSError) as error:
            raise UncertainPush() from error
        if observed_direct_push(edits, self.target, result.stdout, refs.stdout):
            print(f"Direct push unacknowledged. All intended updates on {self.branch} observed remotely.", flush=True)
            return False
        raise DirectPushRefused(result.stderr.decode(errors="replace").strip())

    def fetch_commits(self, heads):
        """Transfer missing immutable objects together. GitHub owns live readiness."""
        heads = list(dict.fromkeys(heads))
        if not heads:
            return
        if any(not re.fullmatch(r"[0-9a-f]{40}", head) for head in heads):
            raise Ineligible("Expected full commit IDs from GitHub")
        data = ("\n".join(heads) + "\n").encode("ascii")
        rows = self.repo.out(
            "cat-file", "--batch-check=%(objectname) %(objecttype)", data=data
        ).splitlines()
        missing = []
        for head, row in zip(heads, rows, strict=True):
            if row == head + " missing":
                missing.append(head)
            elif row != head + " commit":
                raise Ineligible("Unexpected Git object in source commit set")
        if missing:
            self.repo.run(
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--stdin",
                self.url,
                data=("\n".join(missing) + "\n").encode("ascii"),
            )
        try:
            # Only a speed-up: a stale lock left by a killed job must not stop the pass.
            self.keep_haves(heads)
        except (OSError, RuntimeError):
            pass

    def keep_haves(self, heads):
        """Point refs/lit/have/ at the commits just checked, so later fetches send the server
        what is already here instead of downloading the whole history again."""
        keep = {"refs/lit/have/" + head for head in heads}
        old = self.repo.out("for-each-ref", "--format=%(refname)", "refs/lit/have/").splitlines()
        script = "".join(f"delete {name}\n" for name in old if name not in keep)
        script += "".join(f"update refs/lit/have/{head} {head}\n" for head in heads)
        self.repo.run("update-ref", "--stdin", data=script.encode("ascii"))

    def retain_rejection(self, refs, edits, old):
        history = "refs/heads/lit/prior-rejections/" + old
        if history in refs or any(ref == history for ref, _, _ in edits):
            return
        base = refs[self.target]
        self.fetch_commits([base, old])
        reachable = self.repo.run("merge-base", "--is-ancestor", old, base, check=False)
        if reachable.returncode not in (0, 1):
            reachable.check_returncode()
        if reachable.returncode:
            edits.append((history, "", old))

    def clock(self):
        """The time by which a check is still running and not stuck; None when a batch waits for each PR's check."""
        return datetime.now(timezone.utc) if self.early else None

    def register(self, numbers):
        sources = settle(self.repository, pull_many(self.repository, numbers), self.context)
        # Read after any waiting above, so the leases are no older than they need to be.
        refs, edits, returned = self.refs(), [], []
        admitted = 0
        for n, (pr, _) in sources.items():
            head = pr["headRefOid"] if pr else ""
            reason = eligibility(self.repository, self.branch, pr, head, self.context)
            if reason:
                # A head lit already sent back is never close; test that first.
                fresh = refs.get(reject_ref(n)) != head
                if fresh and boards(self.clock(), self.repository, pr, head, self.context, reason):
                    print(f"#{n} boards while {self.context} still runs on it.", flush=True)
                else:
                    print(f"Hold #{n}: {reason}", flush=True)
                    if (
                        self.scout
                        and fresh
                        and awaiting_check(self.repository, pr, head, self.context, reason, datetime.now(timezone.utc))
                    ):
                        self.pending.append(n)
                    continue
            held = refs.get(reject_ref(n))
            if held == head:
                print(f"#{n} failed checks alone at {head[:12]}; waiting for a new push", flush=True)
                continue
            if held:
                self.retain_rejection(refs, edits, held)
                edits.append((reject_ref(n), held, ""))
                returned.append((n, head))
            admitted += 1
            ref = pin_ref(n)
            if refs.get(ref) != head:
                edits.append((ref, refs.get(ref, ""), head))
        if not admitted:
            raise Ineligible("None of the requested source revisions are ready")
        if edits:
            self.fetch_commits(head for _, _, head in edits if head)
            self.push(edits)
        for n, head in returned:
            try:
                github.rest("DELETE", f"repos/{self.repository}/issues/{n}/labels/{RETURNED}")
            except (github.GitHubError, OSError, ValueError):
                pass  # A PR lit never sent back has no label to remove; GitHub answers 404 then.
            print(f"Took #{n} back at {head[:12]}.", flush=True)

    def record(self, value, parent):
        tree = self.repo.out("rev-parse", parent + "^{tree}")
        # Record messages determine commit IDs. Match the native writer even after a later
        # transition adds a field to a record read from an older coordinator.
        order = ("base", "tip", "members", "remaining", "started", "source_green_at", "ready_label",
                 "originals", "individual", "red", "conflict_retry", "closing")
        value = {k: value[k] for k in (*order, *sorted(value.keys() - set(order))) if k in value}
        return self.repo.out(
            "-c",
            "user.name=lit",
            "-c",
            "user.email=batch@localhost",
            "commit-tree",
            tree,
            "-p",
            parent,
            "-m",
            json.dumps(value, separators=(",", ":")),
        )

    def state(self, oid):
        self.fetch_commits([oid])
        record = json.loads(self.repo.out("show", "-s", "--format=%B", oid))
        if "tip" in record:
            name = batch_name(record["base"], record["tip"])
            # Only the immutable Git reconstruction can be cached. Compare the
            # current record and re-read reviews and ready refs every time.
            identity = (record["base"], record["tip"])
            if identity in self.manifest_cache:
                self.manifest_cache.move_to_end(identity)
            else:
                self.manifest_cache[identity] = manifest(self.repo, name, record["tip"], record["base"])
                if len(self.manifest_cache) > 2:  # primary and parallel lanes
                    self.manifest_cache.popitem(last=False)
            members = self.manifest_cache[identity]
            if [list(m) for m in members] != record["members"]:
                raise Ineligible(
                    "Stored source list disagrees with the batch commit graph"
                )
        return record

    def claim(self, refs, base, tip, remaining=(), red=None, fresh=False, isolating=False,
              isolated_sibling=False, guard=(), successor_of=None, displaced=(), silent=0):
        self.fetch_commits([refs[self.target]])
        members = manifest(self.repo, batch_name(base, tip), tip, refs[self.target])
        green, _ = aboard(self.repository, self.branch, members, self.context, self.clock())
        record = dict(
            base=base,
            tip=tip,
            members=members,
            remaining=list(remaining),
            started=now(),
            source_green_at=green,
        )
        if self.scan is not None:
            record["ready_label"] = self.scan[0]
        if red:
            record["red"] = red
        if displaced and set(map(tuple, displaced)).intersection(map(tuple, members)):
            record["retry_after_overtake"] = True
        if silent:
            record["silent"] = silent
        if fresh:
            # Never-failed PRs went first; the next round takes the first suspect group.
            record["fresh"] = True
        if isolating:
            record["isolating"] = True
        if isolated_sibling:
            record["isolated_sibling"] = True
        if successor_of is not None:
            record["successor_of"] = successor_of
        # A single source is a one-member batch too: its batch PR runs the full suites on the exact
        # tree the queue will build, and the queue group reuses that run while main has not moved.
        # (A record marked "individual" by an older coordinator still advances on the original PR.)
        branches = [("refs/heads/" + batch_name(base, tip), "", tip)]
        lock = self.record(record, tip)
        self.push([(self.active, refs.get(self.active, ""), lock), *branches, *guard])
        return lock, record

    def hold_for_boarding(self, aboard, green, ready):
        """A batch about to leave with one PR, while others are still running the required check,
        waits for them: at most `boarding` seconds after the lone PR went green, and never when
        nothing else is close. True when the batch should wait this pass."""
        if not self.boarding or not self.pending or not green:
            return False
        listed = ", ".join(f"#{n}" for n in self.pending)
        waited = int((datetime.now(timezone.utc) - datetime.fromisoformat(green)).total_seconds())
        if waited >= self.boarding:
            print(
                f"Boarding closed: {aboard} went green {waited}s ago, past the {self.boarding}s window; "
                "leaving with 1 aboard.",
                flush=True,
            )
            return False
        left = self.boarding - max(waited, 0)
        print(
            f"Batch plan: holding 1 of {ready} ready PRs ({listed} still running the required check; "
            f"up to {left}s more of the {self.boarding}s window since {aboard} went green).",
            flush=True,
        )
        if self.flight_board:
            print(
                f"Flight board [{self.branch}] | boarding | 1 aboard ({aboard}) | at check-in: {listed} | "
                f"departs within {left}s",
                flush=True,
            )
        return True

    def assemble(self, refs, selected=None, limit=None, why="", boarding=False, sized=False):
        base = refs[self.target]
        pins = {
            int(ref.rsplit("/", 1)[1]): head
            for ref, head in refs.items()
            if re.fullmatch(r"refs/heads/lit/ready/[1-9]\d*", ref)
        }
        rows, greens, running = [], [], False
        requests = [
            (n, head)
            for n, head in (selected if selected is not None else sorted(pins.items()))
            if self.in_scan(n) and pins.get(n) == head
        ]
        sources = settle(self.repository, pull_many(self.repository, (n for n, _ in requests)), self.context)
        for n, head in requests:
            pr, pin = sources[n]
            reason = eligibility(self.repository, self.branch, pr, head, self.context)
            early = bool(reason) and boards(self.clock(), self.repository, pr, head, self.context, reason)
            if reason and not early or pin != head:
                print(f"Hold #{n}: {reason or 'ready ref changed'}", flush=True)
                continue
            running = running or early
            rows.append(dict(number=n, head=head, author=pr["author"]["login"]))
            # Only a fresh cut that may board reads the status time.
            if boarding and self.boarding and self.pending:
                greens.append((trusted_status(self.repository, pr, head, self.context) or {}).get("createdAt", ""))
            else:
                greens.append("")
        ready = len(rows)
        capped = bool(limit) and ready > limit
        if capped:
            # Lowest PR numbers first; the rest stay pinned for the next batch.
            rows, greens = rows[:limit], greens[:limit]
        if not rows:
            return None
        if running and self.exact and ready == 1:
            # A batch would run the same tests on the same tree a second time.
            head = rows[0]["head"]
            self.fetch_commits([base, head])
            if self.repo.run("merge-base", "--is-ancestor", base, head, check=False).returncode == 0:
                print(f"Hold #{rows[0]['number']}: {self.context} is running on the tree that would land", flush=True)
                return None
        if boarding and len(rows) == 1 and limit != 1 and self.hold_for_boarding(f"#{rows[0]['number']}", greens[0], ready):
            self.boarding_hold = True
            return None
        # A limit is named only when it cut the batch; a lane (a suspect group, a singleton) always is.
        reasons = [r for r in (why if capped or not sized else "", "the rest wait for the next batch" if capped else "") if r]
        detail = f" ({'; '.join(reasons)})" if reasons else ""
        print(f"Batch plan: taking {len(rows)} of {ready} ready PRs{detail}.", flush=True)
        self.fetch_commits([base, *(p["head"] for p in rows)])
        changes = verified_changes(self.repo, dict(base=base, changes=rows))
        engine = Engine(self.repo, self.repo.path / "lit-state")
        # Use the parallel engine on the entire ready list. Rebuild only when an
        # author must put a structural resolution on their own source branch.
        while changes:
            tip, accepted = engine.batch(base, changes, lambda _: "model")
            for issue in engine.history[-1]["pending"]:
                print(f"Hold #{issue['number']}: {issue}", flush=True)
            if not accepted:
                return None
            try:
                manifest(self.repo, batch_name(base, tip), tip, base)
                return base, tip
            except SourceResolution as error:
                print(f"Hold #{error.number}: {error}", flush=True)
                changes = [p for p in changes if p["number"] != error.number]
        return None

    def batch_pr(self, record, withdrawn=False):
        name = batch_name(record["base"], record["tip"])
        rows = prior_pulls(self.repository, self.branch, name)
        rows = [p for p in rows if not p["isCrossRepository"]]
        if rows:
            if len(rows) != 1 or rows[0]["headRefOid"] != record["tip"]:
                raise Ineligible("The batch branch or PR was replaced")
            return rows[0]
        if withdrawn:
            raise Ineligible("Source readiness was withdrawn")
        aboard(self.repository, self.branch, record["members"], self.context, self.clock())
        numbers = ", ".join(f"#{n}" for n, _ in record["members"])
        body = (
            "lit collected the following ready source revisions before native queue admission. "
            "The protected merge-group workflow validates the combined change.\n\n"
            + "\n".join(f"- #{n} at `{head}`" for n, head in record["members"])
        )
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "body.md"
            path.write_text(body + "\n", encoding="utf8")
            print(
                create_pull(
                    self.repository,
                    self.branch,
                    name,
                    "lit batch for " + numbers[:180],
                    path,
                    draft=False,
                ),
                flush=True,
            )
        return self.batch_pr(record)

    def finish(self, refs, lock, record, remove=(), pending=None, reject=()):
        self.push(self.finish_edits(refs, lock, record, remove, pending, reject))

    def finish_edits(self, refs, lock, record, remove=(), pending=None, reject=()):
        """The ref updates that close `record`, leaving `pending` (or nothing) as the next record."""
        edits = [
            (pin_ref(n), head, "") for n, head in remove if refs.get(pin_ref(n)) == head
        ]
        for n, head in reject:
            ref = reject_ref(n)
            old = refs.get(ref, "")
            if old == head:
                continue
            if old:
                self.retain_rejection(refs, edits, old)
            edits.append((ref, old, head))
        pending = record.get("remaining", []) if pending is None else pending
        red = record.get("red")
        displaced = []
        if record.get("closing", {}).get("overtaken"):
            displaced = [(n, h) for n, h in record["members"] if refs.get(pin_ref(n)) == h]
        # In the parallel lane a record without a batch would hold both lanes up.
        primary = self.active.startswith("refs/heads/lit/active/")
        silent = record.get("closing", {}).get("silent") if primary else None
        if pending or displaced or silent:
            next = dict(remaining=pending, **({"red": red} if red else {}))
            if displaced:
                next["displaced"] = displaced
            if silent:
                next["silent"] = silent
            if record.get("fresh"):
                next["after_fresh"] = True
            next_lock = self.record(next, lock)
        elif red and "auto" in (self.max_batch, self.stack_depth) and not self.original_prs_only and primary:
            # Keep the red counts between batches; an idle record has nothing left to do.
            next_lock = self.record(dict(remaining=[], red=red), lock)
        else:
            next_lock = ""
        return [*edits, (self.active, lock, next_lock)]

    def advance_individual(self, refs, lock, record):
        number, head = record["members"][0]
        pr, pin = pull(self.repository, number)
        if not self.submit_individual(number, head, pr, pin, record["started"]):
            return False
        self.finish(refs, lock, record, record["members"])
        return True

    def submit_individual(self, number, head, pr, pin, started):
        if pr and pr["headRefOid"] == head and pr["isInMergeQueue"]:
            print(f"Original PR #{number} is in the protected queue.", flush=True)
        elif pin == head:
            reason = eligibility(self.repository, self.branch, pr, head, self.context)
            if reason and "(UNKNOWN)" in reason:
                return False
            if reason:
                print(f"Released #{number}: {reason}", flush=True)
            else:
                # Do not retry a failed or withdrawn native submission if the
                # client lost its response or restarted after the entry finished.
                timeline = graphql(
                    """query($o:String!,$r:String!,$n:Int!){repository(owner:$o,name:$r){
                      pullRequest(number:$n){timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){
                      nodes{... on RemovedFromMergeQueueEvent{createdAt}}}}}}""",
                    dict(zip(("o", "r", "n"), [*self.repository.split("/"), number])),
                )["repository"]["pullRequest"]["timelineItems"]["nodes"]
                if timeline and datetime.fromisoformat(
                    timeline[-1]["createdAt"]
                ) >= datetime.fromisoformat(started):
                    print(
                        f"Original PR #{number} already left the native queue.",
                        flush=True,
                    )
                else:
                    enqueue(pr["id"], head)
                    print(
                        f"Submitted original PR #{number} to the protected queue.",
                        flush=True,
                    )
        return True

    def drain_originals(self, refs, lock, record):
        # Persist the heads and starting time before any GitHub mutation so
        # recovery can recognize entries that were already removed from the queue.
        pins = sorted(
            (int(ref.rsplit("/", 1)[1]), head)
            for ref, head in refs.items()
            if re.fullmatch(r"refs/heads/lit/ready/[1-9]\d*", ref)
        )
        members = record.get("originals", [])
        tracked = {(n, head) for n, head, _ in members}
        started = now()
        new = [(n, head, started) for n, head in pins if (n, head) not in tracked]
        if new:
            parent = lock or refs[self.target]
            self.fetch_commits([parent])
            claim = self.record(dict(originals=[*members, *new]), parent)
            self.push([(self.active, lock, claim)])
            return True
        if not members:
            if lock:
                self.finish(refs, lock, record, pending=[])
            return False
        sources = pull_many(self.repository, (n for n, _, _ in members))
        pending, done = [], []
        for number, head, started in members:
            pr, pin = sources[number]
            if self.submit_individual(number, head, pr, pin, started):
                done.append((number, head))
            else:
                pending.append((number, head, started))
        if not pending:
            self.finish(refs, lock, record, done)
        elif done:
            updated = self.record(dict(originals=pending), lock)
            edits = [(pin_ref(n), h, "") for n, h in done if refs.get(pin_ref(n)) == h]
            self.push([*edits, (self.active, lock, updated)])
        else:
            return "waiting"
        return True

    def group_on_branch(self, refs, group):
        """Whether the protected group is built directly on the branch, so that a failure of it is
        this batch's own and not a predecessor's."""
        try:
            self.fetch_commits([refs[self.target], group])
            return self.repo.run("merge-base", "--is-ancestor", group + "^1", refs[self.target], check=False).returncode == 0
        except (RuntimeError, Ineligible, subprocess.SubprocessError):
            return False

    def advance(self, refs, lock, record):
        self.group_seen, self.flying = False, None
        if record.get("individual"):
            return self.advance_individual(refs, lock, record)
        # A Git ref just deleted by the tick may still appear in GraphQL.
        withdrawn = "ready_label" in record and any(
            refs.get(pin_ref(n)) != h or not self.in_scan(n) for n, h in record["members"]
        )
        if not withdrawn and "successor_of" not in record:
            progress = self.direct(refs, lock, record)
            if progress is not None:
                return progress
        try:
            row = self.batch_pr(record, withdrawn)
        except Ineligible as error:
            if "(UNKNOWN)" in str(error):
                return False
            # No wrapper exists yet or the branch was replaced. Leave source pins
            # intact so the next collection can admit the still-eligible subset.
            if "batch branch" in str(error):
                raise
            self.finish(refs, lock, record)
            return True
        number, tip = row["number"], record["tip"]
        self.flying = number
        if row["state"] == "MERGED":
            if self.staged_after(record):
                return False  # Account for both landings in queue order after promotion.
            self.fetch_commits([refs[self.target]])
            self.repo.run("merge-base", "--is-ancestor", tip, refs[self.target])
            print(
                f"Landed batch #{number} with {len(record['members'])} source PRs.",
                flush=True,
            )
            log_round(record, row.get("mergedAt"), True)
            landed = record
            record = counted(record, 0, len(record["members"]))
            self.finish(refs, lock, record, record["members"])
            # After the closing push: a push that loses its race is retried, and must not repeat the notes.
            self.landed_notes(f"Batch #{number}", landed, row.get("mergedAt"))
            return True
        if "closing" in record:
            if row["state"] == "OPEN":
                github.rest("PATCH", f"repos/{self.repository}/pulls/{number}", body=dict(state="closed"))
            plan = record["closing"]
            self.finish(refs, lock, record, plan["remove"], plan["pending"], plan.get("reject", ()))
            return True
        if row["state"] == "CLOSED":
            print(f"Batch #{number} closed; releasing its pins.", flush=True)
            self.finish(refs, lock, record, record["members"])
            return True
        if withdrawn:
            print(f"Withdrawing batch #{number}: source readiness was withdrawn or replaced", flush=True)
            self.plan_close(lock, record, [], record["remaining"])
            return True
        try:
            _, running = aboard(self.repository, self.branch, record["members"], self.context, self.clock())
        except Ineligible as error:
            # GitHub briefly reports UNKNOWN while recomputing mergeability.
            if "(UNKNOWN)" in str(error):
                return False
            print(f"Withdrawing batch #{number}: {error}", flush=True)
            self.plan_close(lock, record, [], record["remaining"])
            return True
        pr, _ = pull(self.repository, number)
        if not pr or pr["headRefOid"] != tip or pr["baseRefName"] != self.branch:
            raise Ineligible("The batch PR was retargeted or its head was replaced")
        if pr["isDraft"]:
            events = graphql(
                """query($o:String!,$r:String!,$n:Int!){repository(owner:$o,name:$r){
              pullRequest(number:$n){timelineItems(last:1,itemTypes:[CONVERT_TO_DRAFT_EVENT]){nodes{__typename}}}}}""",
                dict(zip(("o", "r", "n"), [*self.repository.split("/"), number])),
            )
            if events["repository"]["pullRequest"]["timelineItems"]["nodes"]:
                # A reviewer explicitly put the batch back into draft.
                return False
            ready_for_review(self.repository, number)
            return True
        if pr["isInMergeQueue"]:
            entry = pr.get("mergeQueueEntry") or {}
            group = (entry.get("headCommit") or {}).get("oid")
            self.group_seen = bool(group)
            fast = not self.staged_after(record) and len(record["members"]) > 1 and entry.get("position") == 1 and group
            if fast and record.get("stacked") and not self.group_on_branch(refs, group):
                print(f"Batch #{number}: group {group[:12]} is not built on {self.branch} yet; its predecessor may own a failure.", flush=True)
                fast = False
            if fast:
                try:
                    failed = failed_queue_check(self.repository, number, tip, group)
                except (RuntimeError, ValueError, KeyError, TypeError) as exc:
                    print(f"Could not read required queue checks: {exc}", flush=True)
                    failed = None
                if failed:
                    age = int((datetime.fromisoformat(now()) - datetime.fromisoformat(record["started"])).total_seconds())
                    print(f"Batch #{number}: required check {failed} failed on {group} after {age}s; splitting.", flush=True)
                    remove, pending, why, tests = self.blame(number, record, {}, group)
                    print(f"Batch #{number}: {why}", flush=True)
                    self.plan_close(lock, counted(record, len(remove), decided(record["members"], pending)), remove, pending,
                                    **(dict(reject=remove) if remove else {}))
                    self.return_to_authors(number, record, remove, failed, tests)
                    return True
            if group and not record.get("isolating") and not record["remaining"]:
                if self.stack_depth == "plan":
                    self.plan_stack(refs, record, number)
                elif stack_depth_for(self.stack_depth, record) >= 1:
                    try:
                        if self.start_successor(refs, lock, record, number):
                            return True
                    except Ineligible as why:
                        print(f"Parallel lane held: {why}", flush=True)
            detail = (
                f"protected group {group[:12]} assigned"
                if group
                else "waiting for a protected group commit"
            )
            return self.wait_reason(
                number,
                record,
                f"native queue {entry.get('state')}, position {entry.get('position')}, {detail}",
            )
        if pr["mergeStateStatus"] == "DIRTY":
            if self.staged_after(record):
                return self.wait_reason(number, record, "waiting for predecessor settlement before recollecting a conflict")
            print(
                f"Batch #{number} conflicts with current main; recollecting.",
                flush=True,
            )
            self.plan_close(lock, record, [], record["remaining"])
            return True
        timeline = graphql(
            """query($o:String!,$r:String!,$n:Int!){repository(owner:$o,name:$r){
          pullRequest(number:$n){timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){
          nodes{... on RemovedFromMergeQueueEvent{id reason}}}}}}""",
            dict(zip(("o", "r", "n"), [*self.repository.split("/"), number])),
        )
        removed = timeline["repository"]["pullRequest"]["timelineItems"]["nodes"]
        trusted = trusted_status(self.repository, pr, tip, self.context) or {}
        status = trusted.get("state")
        removal = removed[-1] if removed else None
        reason = removal["reason"] if removal else None
        # The name of the check that failed, and the status that names its run: what lit asks for, the
        # full test it would land the batch on, or something else that the branch requires.
        full = trusted_status(self.repository, pr, tip, self.direct_context) if self.direct_context else None
        merge, lost = pr["mergeStateStatus"], None
        if status in ("FAILURE", "ERROR"):
            lost = self.context, trusted
        elif full and full.get("state") in ("FAILURE", "ERROR"):
            lost = self.direct_context, full
        elif merge == "BLOCKED":
            lost = self.lost(number, tip)
        red = lost is not None
        # UNSTABLE: it can be merged, but a check that the branch does not require has not passed.
        green = (not red and status == "SUCCESS" and pr["reviewDecision"] in (None, "APPROVED")
                 and (merge == "CLEAN" or merge == "UNSTABLE" and self.enough(number, pr, record)))
        if green and running:
            return self.wait_reason(
                number, record, f"batch checks passed; {self.context} still runs on {', '.join(f'#{n}' for n in running)}")
        if self.staged_after(record) and (removal or red):
            return self.wait_reason(number, record, "waiting for predecessor settlement before handling a failed admission")
        if record.get("stacked") and reason == "failed_checks" and not red:
            if "confirm_removal" not in record:
                updated = dict(record, confirm_removal=removal["id"])
                self.push([(self.active, lock, self.record(updated, lock))])
                return True
            if record["confirm_removal"] == removal["id"]:
                if green:
                    return self.admit_checked(refs, lock, record, pr, None)
                return self.wait_reason(number, record, "waiting to confirm the failed group after promotion")
        # A conflicting predecessor may itself fail and leave. That rejection
        # contains no failed test from this batch. Keep its existing green PR.
        if reason == "merge_conflict" and not red:
            if green:
                return self.admit_checked(refs, lock, record, pr, removal)
            return self.wait_reason(
                number,
                record,
                "rechecking the existing batch after a native merge conflict",
            )
        if removed or red:
            if reason in (None, "merge_conflict"):
                reason = "failed_checks"
            members = record["members"]
            print(f"Batch #{number} left admission: {reason}", flush=True)
            log_round(record, now(), False)
            # A red PR status names the check that failed; a queue removal does not.
            check, trusted = lost or (None, trusted)
            if check and check != self.context:
                print(f"Batch #{number}: {check} failed.", flush=True)
            if reason == "failed_checks" and len(members) > 1:
                remove, pending, why, tests = self.blame(number, record, trusted)
                print(f"Batch #{number}: {why}", flush=True)
                self.plan_close(
                    lock,
                    counted(record, len(remove), decided(record["members"], pending)),
                    remove,
                    pending,
                    **(dict(reject=remove) if remove else {}),
                )
                self.return_to_authors(number, record, remove, check, tests)
            else:
                rejected = reason == "failed_checks"
                tests = sorted(self.failed_reads(number, trusted)) if rejected else []
                self.plan_close(
                    lock,
                    counted(record, len(members), len(members)) if rejected else record,
                    members,
                    record["remaining"],
                    **(dict(reject=members) if rejected else {}),
                )
                if rejected:
                    self.return_to_authors(number, record, members, check, tests)
            return True
        if green:
            if merge == "UNSTABLE":
                print(f"Batch #{number} has a check that has not passed, which {self.branch} does not require.", flush=True)
            # One that was cut behind another batch keeps that mark after it takes the lead. By then it
            # is a batch like any other, and its own full test on the current target is enough.
            if not self.staged_after(record):
                progress = self.direct_batch(refs, lock, record, pr)
                if progress is not None:
                    return progress
            return self.admit_checked(refs, lock, record, pr, None)
        age = None if self.staged_after(record) else self.forsaken(number, record, bool(trusted))
        if age is not None:
            print(f"Batch #{number}: nothing has happened to its checks for {int(age // 60)} minutes and no run for it "
                  "is left, but it has neither passed nor failed. Testing its PRs again.", flush=True)
            pending = record["remaining"]
            if record.get("isolating"):
                pending = [record["members"], *pending]
            plan = dict(remove=[], pending=pending, silent=record.get("silent", 0) + 1)
            self.push([(self.active, lock, self.record(dict(record, closing=plan), lock))])
            return True
        return self.wait_reason(
            number,
            record,
            f"batch checks {status or 'pending'}, GitHub merge state {pr['mergeStateStatus']}",
        )

    def holds_group(self, record):
        """The number of `record`'s batch PR while it holds a protected merge-queue group. Reads
        only; a record with no batch PR yet, or one that cannot be read, holds none."""
        if "tip" not in record or "base" not in record:
            return None
        try:
            rows = prior_pulls(self.repository, self.branch, batch_name(record["base"], record["tip"]))
            row = next((p for p in rows if p["headRefOid"] == record["tip"] and not p["isCrossRepository"]), None)
            if not row:
                return None
            pr, _ = pull(self.repository, row["number"])
        except (RuntimeError, ValueError, KeyError, TypeError, github.GitHubError):
            return None
        group = ((pr or {}).get("mergeQueueEntry") or {}).get("headCommit") or {}
        return row["number"] if pr and pr.get("isInMergeQueue") and group.get("oid") else None

    def peer_holds(self):
        """The other lane's batch PR, when it holds a protected merge-queue group right now: a
        direct landing would move the branch under that group and restart its run."""
        return self.holds_group(self.peer) if self.peer else None

    def companion_record(self, companion):
        """The parallel lane's record, or None when there is none or it cannot be read."""
        if not companion:
            return None
        try:
            return self.state(companion)
        except (ValueError, KeyError, RuntimeError, OSError, subprocess.SubprocessError):
            return None

    def queue_instead(self, lock, record, why):
        print(f"Batch {record['tip'][:12]} goes through the merge queue: {why}", flush=True)
        self.push([(self.active, lock, self.record(dict(record, direct=why), lock))])
        return True

    def direct(self, refs, lock, record):
        """Land the batch on the branch itself when its members' own full-suite checks cover it.

        Returns the pass's progress, or None to use the merge queue."""
        context, members = self.direct_context, record["members"]
        if not context or "direct" in record or "refused" in record or not members:
            return None
        base, tip, target = record["base"], record["tip"], refs[self.target]
        self.fetch_commits([target, base, tip])
        short = tip[:12]
        landed = counted(record, 0, len(members))
        ancestor = self.repo.run("merge-base", "--is-ancestor", tip, target, check=False)
        if ancestor.returncode == 0:
            print(f"Landed batch {short} directly with {len(members)} source PRs.", flush=True)
            self.finish(refs, lock, landed, members)
            return True
        if record.get("isolated_sibling") and self.repo.out("rev-parse", tip + "^{tree}") != self.repo.out("rev-parse", members[0][1] + "^{tree}"):
            return self.queue_instead(lock, record, "isolated source requires its exact combined tree")
        if target != base:
            return self.queue_instead(lock, record, f"{self.branch} moved since the batch was built")
        try:
            verify_sources(self.repository, self.branch, members, self.context)
        except Ineligible:
            return None
        sources = pull_many(self.repository, [n for n, _ in members])
        for number, head in members:
            pr = sources[number][0]
            if pr["reviewDecision"] not in (None, "APPROVED"):
                return self.queue_instead(lock, record, f"#{number} is not approved")
            status = trusted_status(self.repository, pr, head, context)
            state = status and status.get("state")
            if state == "SUCCESS":
                continue
            if state is None:
                return self.queue_instead(lock, record, f"#{number} has no {context} status")
            return self.queue_instead(lock, record, f"#{number}'s {context} is {state}")
        if self.exact:
            why = self.inexact(tip, members, context)
            if why:
                return self.queue_instead(lock, record, why)
        names = lambda a, b: sorted(changed_paths(self.repo.path, a, b))
        footprints = []
        for number, head in members:
            start = self.repo.out("merge-base", head, base)
            footprints.append((number, names(start, head), names(start, base), names(head, tip)))
        why = direct_overlap(self.branch, footprints, names(base, tip))
        if why:
            return self.queue_instead(lock, record, why)
        peer = self.peer_holds()
        if peer:
            return self.queue_instead(lock, record, f"batch #{peer} holds a protected merge-queue group, and landing directly would restart its run")
        return self.land(refs, lock, record)

    def inexact(self, tip, members, context):
        """Why `tip` is not exactly the tree its one source passed `context` on, if it is not."""
        if len(members) != 1:
            return f"{len(members)} PRs aboard: an exact landing takes one PR whose {context} ran on the tree that lands"
        number, head = members[0]
        if self.repo.out("rev-parse", tip + "^{tree}") != self.repo.out("rev-parse", head + "^{tree}"):
            return f"#{number}'s {context} ran on a tree without what {self.branch} gained since, so it is tested again"
        return None

    def direct_batch(self, refs, lock, record, pr):
        """Land a batch whose PR passed the full-suite status at its exact tip on the current target.

        The tree that was tested is then the tree that lands. Returns the pass's progress, or None."""
        context = self.direct_context
        if not context:
            return None
        if "refused" in record or refs.get(self.target) != record["base"]:
            return None
        status = trusted_status(self.repository, pr, record["tip"], context)
        if not status or status.get("state") != "SUCCESS":
            return None
        peer = self.peer_holds()
        if peer:
            print(f"Batch {record['tip'][:12]} waits behind batch #{peer} in the merge queue: that batch holds a protected group, and landing directly would restart its run.", flush=True)
            return None
        return self.land(refs, lock, record)

    UNREAD = (RuntimeError, OSError, ValueError, KeyError, TypeError, github.GitHubError)

    def air(self, commit, number):
        return checks_in_the_air(self.repository, commit, number, {self.context, self.direct_context})

    def lost(self, number, tip):
        """The failed check, by name and with the page of its run, for which batch PR `number` will not
        land whatever lit's own two say: one that the branch requires as well."""
        try:
            return lost_check(listed_checks(self.repository, tip, number))
        except self.UNREAD as error:
            print(f"Could not read the checks of batch #{number}: {error}", flush=True)
            return None

    def enough(self, number, pr, record):
        """Whether batch PR `number`, which has passed all it has to, should land although other checks
        of it failed or still run. GitHub would let it. One that runs may be what brings the status for
        landing directly, so lit waits for that, while they show signs of life."""
        if not self.direct_context:
            return True
        status = trusted_status(self.repository, pr, record["tip"], self.direct_context)
        if status and status.get("state") not in ("PENDING", "EXPECTED"):
            return True
        try:
            air = self.air(record["tip"], number)
            silent = self.quiet(record, air) >= STALLED
            if status:  # Its run tells whether it still works on that.
                return silent and not at_work(self.repository, air.runs)
            return silent or not air.open
        except self.UNREAD:
            return False

    def forsaken(self, number, record, posted):
        """For how many seconds nothing has happened to batch PR `number`, where that is so long that
        nothing ever will: GitHub can lose a run, and one that was cancelled leaves its status pending.
        Only where the batch waits for a run of this repository, as it does until lit's own status is
        `posted`: a person or another service may take as long as they like. Each time in a row it takes
        twice as long, up to eight times. None: wait."""
        limit = STALLED << min(record.get("silent", 0), 3)
        try:
            if (datetime.now(timezone.utc) - datetime.fromisoformat(record["started"])).total_seconds() < limit:
                return None
            air = self.air(record["tip"], number)
            age = self.quiet(record, air)
            if not limit <= age < math.inf or posted and not air.owed:
                return None
            runs = unfinished_runs(self.repository, record["tip"])
            if runs is None or at_work(self.repository, runs | air.runs):
                return None
            # Nothing tells of a run that tests the commit from outside until it posts its status.
            sure = air.owed or age >= limit // STALLED * LONGEST or self.at_home(*record["members"][0])
            return age if sure else None
        except self.UNREAD:
            return None  # What cannot be read counts as running.

    def at_home(self, number, head):
        """Whether the workflow that posts lit's status runs for the commit itself, as it did for PR
        `number`. A run that tests it from outside belongs to another commit."""
        pr, _ = pull(self.repository, number)
        status = trusted_status(self.repository, pr, head, self.context)
        if not status:
            return False
        run = status["targetUrl"].rsplit("/", 1)[1]
        return github.rest("GET", f"repos/{self.repository}/actions/runs/{run}").get("head_sha") == head

    @staticmethod
    def quiet(record, air):
        """Seconds since batch `record` last showed a sign of life: it left, or a check began or ended."""
        clock, ages = datetime.now(timezone.utc), []
        for t in (record.get("started"), air.moved):
            try:
                ages.append((clock - datetime.fromisoformat(t)).total_seconds())
            except (TypeError, ValueError):
                continue
        # A time slightly ahead is a clock that differs from GitHub's.
        return min((age for age in ages if age > -300), default=math.inf)

    def gate(self, record, number, head):
        """(what the batch in flight `record` is doing that is worth waiting for, its failed check),
        for the proven PR `number` at `head` that could land ahead of it. Both None: it may land.

        Landing it starts the batch over, so one PR gains a round and each other PR aboard loses one.
        That may throw away at most OVERTAKE_LOSS, 20 PR-minutes: how long the batch has flown times
        the others aboard. That is 20 minutes of a batch with one other PR and about 3 minutes of a
        batch with seven, about what waiting for one more flight costs the PR that wanted to go alone.
        A batch that already lost its turn keeps it. Not longer than it is worth: a batch that failed
        a check it has to pass will not land, and one that shows no sign of life for an hour is stuck,
        not nearly done. A test that takes longer shows none in between, so it is twice as long as the
        longest took for the PR."""
        def read(commit, pr):
            try:
                return self.air(commit, pr) if pr else Air()
            except self.UNREAD:
                return Air()  # Checks that cannot be read say nothing.

        air = read(record["tip"], self.flying)
        red, own = {check for check, needed in air.red.items() if needed}, None
        if red:
            # One that is red on the waiting PR too, which passed all it has to, decides nothing.
            own = read(head, number)
            red -= set(own.red)
        if red:
            return None, min(red)
        quiet = self.quiet(record, air)
        if quiet >= STALLED:
            own = own or read(head, number)
            if quiet >= 2 * own.longest:
                return None, None
        if record.get("retry_after_overtake"):
            return "is retrying after a direct landing", None
        others = sum(n != number for n, _ in record["members"])
        flown = max(0, int((datetime.now(timezone.utc) - datetime.fromisoformat(record["started"])).total_seconds()))
        if flown * others <= OVERTAKE_LOSS:
            return None, None
        s = "" if others == 1 else "s"
        return f"has {others} other PR{s} aboard and has flown {flown}s, and landing directly would start them over", None

    def overtake(self, refs, lock, record):
        """Land a ready PR on its own when nothing is left to test for it.

        Its head already holds the branch's tip and passed the direct-landing status, so the
        branch fast-forwards to the exact commit that was tested. With a batch in flight, a PR
        waiting at the gate is tried first, then one aboard it; the batch was built on the old tip
        and can no longer land as tested, so the same push recollects it on the new one, and `gate`
        says when that costs more than it gains. A batch with a failed check is not recollected as
        it was: what failed together is tested apart, or the next batch would fail the same way.
        Without a flight, it runs before a new batch is cut, so a proven PR is not tested again
        inside a batch. A batch that holds a protected merge-queue group is not overtaken, nor one
        isolating a suspect group: ready PRs already fly beside that in the parallel lane. Only with
        --direct-drift none: there a batch of two never lands directly, while the file rule can land
        proven PRs together. True when it landed."""
        context = self.direct_context
        if (not context or not self.exact or "closing" in record or record.get("isolating")
                or "successor_of" in record or record.get("individual") or "originals" in record):
            return False
        target = refs.get(self.target)
        if not target:
            return False
        flight = record["tip"][:12] if "tip" in record else None
        aboard = {n for n, _ in record.get("members", [])} if flight else set()
        pins = [(n, h) for n, h in self.pinned_ready(refs) if n in aboard or self.in_scan(n)]
        found = None
        for group in ([p for p in pins if p[0] not in aboard], [p for p in pins if p[0] in aboard]):
            if not group:
                continue
            self.fetch_commits([target, *(h for _, h in group)])
            ahead = [(n, h) for n, h in group
                     if self.repo.run("merge-base", "--is-ancestor", target, h, check=False).returncode == 0]
            if not ahead:
                continue
            sources = pull_many(self.repository, [n for n, _ in ahead])
            for n, h in ahead:
                pr, pin = sources.get(n, (None, None))
                if pr is None or pin != h:
                    continue
                try:
                    if eligibility(self.repository, self.branch, pr, h, self.context):
                        continue
                except (KeyError, TypeError, ValueError):
                    continue
                status = trusted_status(self.repository, pr, h, context)
                if status and status.get("state") == "SUCCESS":
                    found = (n, h, status.get("createdAt"))
                    break
            if found:
                break
        if not found:
            return False
        n, h, green = found
        branch = self.branch
        edits = [(pin_ref(n), h, ""), (self.target, target, h)]
        red = None
        if flight:
            busy, red = self.gate(record, n, h)
            if busy:
                print(f"#{n} passed its {context} on {branch}'s tip but waits: batch {flight} {busy}.", flush=True)
                return False
            batch = self.holds_group(record)
            if batch:
                print(f"#{n} passed its {context} on {branch}'s tip but waits: batch #{batch} holds a protected merge-queue group, and landing directly would restart its run.", flush=True)
                return False
            plan = dict(remove=[], pending=record.get("remaining", []))
            if red:
                members = [[o, head] for o, head in record["members"] if o != n]
                mid = len(members) // 2
                plan["pending"] = [g for g in (members[:mid], members[mid:]) if g] + plan["pending"]
            else:
                plan["overtaken"] = True
            edits.append((self.active, lock, self.record(dict(record, closing=plan), lock)))
        try:
            if not self.push_direct(edits):
                return True
        except DirectPushRefused as error:
            print(f"#{n} did not land on its own: {branch} refused lit's push: {refusal(str(error))}", flush=True)
            return False
        end = now()
        ahead = f" ahead of batch {flight}" if flight else ""
        print(f"Landed #{n} directly on {branch}{ahead}: its {context} passed on {h[:12]}, which already holds {branch}'s tip, so {branch} moved to the exact commit that was tested.", flush=True)
        try:
            t = int((datetime.fromisoformat(end) - datetime.fromisoformat(green)).total_seconds())
            if t >= 0:
                print(f"Source #{n} checks-to-main: {t}s", flush=True)
        except (TypeError, ValueError):
            pass
        if red:
            print(f"Batch {flight} was built on the old {branch}, and its {red} had failed: testing its PRs again apart from the others.", flush=True)
        elif flight:
            print(f"Batch {flight} was built on the old {branch}; recollecting it.", flush=True)
        self.landed_notes(f"#{n}", dict(members=[[n, h]]), end)
        return True

    def land(self, refs, lock, record):
        """Push the batch tip to the target in the same atomic push that closes the batch."""
        members, short = record["members"], record["tip"][:12]
        edits = self.finish_edits(refs, lock, counted(record, 0, len(members)), members)
        try:
            if not self.push_direct([*edits, (self.target, record["base"], record["tip"])]):
                return True
        except DirectPushRefused as error:
            why = f"{self.branch} refused lit's push: {refusal(str(error))}"
            print(f"Batch {short} goes through the merge queue: {why}", flush=True)
            self.push([(self.active, lock, self.record(dict(record, refused=why), lock))])
            return True
        end = now()
        log_round(record, end, True)
        listed = ", ".join(f"#{n}" for n, _ in members)
        print(
            f"Landed batch {short} directly on {self.branch} with {len(members)} source PRs: {listed}.",
            flush=True,
        )
        self.landed_notes(f"Batch {short}", record, end)
        return True

    def blame(self, number, record, trusted, group=None):
        """Who leaves a failed batch, from what its failing test files read (see split_failed),
        and the failing test files themselves."""
        members = record["members"]
        failed, changes = {}, None
        try:
            changes = member_changes(self.repo, record)
            failed = self.failed_reads(number, trusted, group)
        except (RuntimeError, OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
            # Blame only narrows a split; whatever stops it, the batch is halved as before.
            print(f"Blame unavailable: {error!r}", flush=True)
        limit = batch_limit(self.max_batch, record)
        return (*split_failed(members, record["remaining"], failed, changes, limit), sorted(failed))

    def failed_reads(self, number, trusted, group=None):
        """{failing test file: what it read} from the receipts of batch #number's newest merge
        group, or of the run behind its PR status; empty when the runs kept no receipts."""
        run = (trusted.get("targetUrl") or "").rsplit("/", 1)[-1]
        try:
            listing = github.rest(
                "GET",
                f"repos/{self.repository}/actions/runs",
                dict(event="merge_group", per_page=100),
            )
            runs = queue_runs((listing or {}).get("workflow_runs") or [], self.branch, number, group)
        except (github.GitHubError, OSError, ValueError, KeyError, TypeError):
            runs = []
        if not runs and group is None and run.isdigit():
            runs = [run]
        reports = []
        for each in runs:
            with tempfile.TemporaryDirectory(prefix="lit-receipts-") as directory:
                reports.append(run_receipts(self.repository, each, directory))
        return group_failures(reports)

    def stacking_clause(self, record, successor, waiting):
        """What stacking does for the flight in the air; empty while --stack-depth is off or when it
        has nothing to say that is true."""
        if successor:
            return f"; flight {successor['tip'][:12]} is stacked behind it (depth 1 of 1)"
        if not self.stack_depth:
            return ""
        if record.get("isolating") or record.get("remaining") or not waiting:
            return ""
        if self.stack_depth != "plan" and stack_depth_for(self.stack_depth, record) == 0:
            return (f"; stacking holds at depth 0: this flight is {flight_red(record):.2f} likely to go red "
                    f"(limit {STACK_RED_LIMIT:.2f})")
        if self.group_seen:
            return ""
        verb = "would stack" if self.stack_depth == "plan" else "stacks"
        return f"; a ready PR {verb} behind it once GitHub assigns it a protected group"

    def in_scan(self, number):
        """Don't claim a replacement or concurrent pin that wasn't in this tick's scan."""
        return self.scan is None or number in self.scan[1]

    def pinned_ready(self, refs, exclude=()):
        """The pinned ready PRs, lowest number first, that are not in `exclude`."""
        return sorted((int(m[1]), h) for r, h in refs.items()
                      if (m := re.fullmatch(r"refs/heads/lit/ready/([1-9]\d*)", r)) and int(m[1]) not in exclude)

    def plan_stack(self, refs, record, number):
        """Log-only stacking: say what depth 1 would have cut behind this flight, and when."""
        if "refs/heads/lit/parallel/" + self.branch in refs:
            return
        held = {n for n, _ in record["members"]}
        fresh = self.pinned_ready(refs, held)
        if not fresh:
            return
        try:
            age = f"{int((datetime.now(timezone.utc) - datetime.fromisoformat(record['started'])).total_seconds())}s after it took off"
        except (KeyError, TypeError, ValueError):
            age = "while it is in the air"
        listed = ", ".join(f"#{n}" for n, _ in fresh)
        print(f"Stack plan: would stack {listed} behind flight {record['tip'][:12]} (#{number}), {age}; nothing was cut.", flush=True)

    def in_flight(self, refs, record, successor=None, *, parallel=None):
        """Count the occupied lane even if stacking has since been turned off."""
        aboard = {n for n, _ in record.get("members", [])}
        tip = record["tip"][:12]
        companion = parallel or successor
        other = companion if companion and "tip" in companion else None
        taken = [n for n, _ in (other or {}).get("members", [])]
        successor = other if other and "successor_of" in other else None
        occupied = other or "refs/heads/lit/parallel/" + self.branch in refs
        if occupied and (not taken or (not successor and len(taken) != 1)):
            print(f"Batch plan: no new batch while {tip} is in flight with {len(aboard)} aboard; "
                  "ready count unavailable while the parallel lane is held.", flush=True)
            return
        waiting = [n for n, _ in self.pinned_ready(refs, aboard.union(taken))]
        listed = ", ".join(f"#{n}" for n in waiting)
        queue = (
            "nothing else is ready" if not waiting
            else f"1 ready PR waits for it ({listed})" if len(waiting) == 1
            else f"{len(waiting)} ready PRs wait for it ({listed})"
        )
        clause = (f"; flight {other['tip'][:12]} is checking #{taken[0]} in parallel" if other and not successor
                  else self.stacking_clause(record, successor, waiting))
        print(f"Batch plan: no new batch while {tip} is in flight with {len(aboard)} aboard; {queue}{clause}.", flush=True)
        if self.flight_board:
            if other:
                detail = f"lands with flight {tip}, behind it" if successor else f"#{taken[0]} in parallel"
                print(f"Flight board [{self.branch}] | flight {other['tip'][:12]} | {detail}", flush=True)
            try:
                air = f"in the air {int((datetime.now(timezone.utc) - datetime.fromisoformat(record['started'])).total_seconds())}s"
            except (KeyError, TypeError, ValueError):
                air = "in the air"
            print(
                f"Flight board [{self.branch}] | flight {tip} | {len(aboard)} aboard | {air} | {len(waiting)} at the gate",
                flush=True,
            )

    def landed_notes(self, flight, record, end):
        """The flight-board line for a landed batch and, with flight notes on, one short comment on
        each source. A comment that cannot be posted never fails a landing."""
        if not self.flight_board and not self.flight_notes:
            return
        try:
            rnd = int((datetime.fromisoformat(end) - datetime.fromisoformat(record["started"])).total_seconds())
            rnd = rnd if rnd >= 0 else None
        except (KeyError, TypeError, ValueError):
            rnd = None
        members = record["members"]
        if self.flight_board and end:
            tail = f", {rnd}s from intake" if rnd is not None else ""
            print(f"Flight board [{self.branch}] | {flight} | {len(members)} aboard | landed{tail}", flush=True)
        if not self.flight_notes:
            return
        for n, _ in members:
            note = landed_note(flight, self.branch, len(members) - 1, rnd)
            try:
                github.rest("POST", f"repos/{self.repository}/issues/{n}/comments", body=dict(body=note))
            except Exception:
                continue
            print(f"Told #{n} how its flight went.", flush=True)

    def return_to_authors(self, number, record, reject, check, tests):
        """Tell each source in `reject` that batch #number failed with it and send it back to its
        author: one comment naming the main commit, the failing check and the failing tests, and
        the lit-returned label. A new push takes the PR back (see register)."""
        for source, head in reject:
            issue = f"repos/{self.repository}/issues/{source}"
            try:
                github.rest("POST", f"{issue}/comments",
                            body=dict(body=returned_note(number, record["base"], head, check, tests, self.flight_notes)))
                github.rest("POST", f"{issue}/labels", body=dict(labels=[RETURNED]))
            except (github.GitHubError, OSError, ValueError):
                print(f"Could not return #{source} to its author; its rejection still holds.", flush=True)
                continue
            print(f"Returned #{source} to its author with the {RETURNED} label.", flush=True)

    def wait_reason(self, number, record, reason):
        # Preserve the batch start across process restarts. Each source's exact
        # green time is available separately, so this clock never claims to
        # measure a review or check that happened before intake.
        current = datetime.now(timezone.utc)
        age = int((current - datetime.fromisoformat(record["started"])).total_seconds())
        green = [
            datetime.fromisoformat(t)
            for t in record.get("source_green_at", {}).values()
        ]
        source_age = int((current - min(green)).total_seconds()) if green else None
        notice = (number, reason, age // 120)
        if notice != self.last_wait:
            source = (
                f", {source_age}s since oldest source check passed (target 120s)"
                if green
                else ""
            )
            print(f"Batch #{number}, {age}s since intake{source}: {reason}", flush=True)
            self.last_wait = notice
        return False

    def queue_boundary(self):
        owner, name = self.repository.split("/")
        queue = graphql(
            """query($o:String!,$r:String!,$b:String!){repository(owner:$o,name:$r){
              mergeQueue(branch:$b){entries(last:1){nodes{pullRequest{number headRefOid} headCommit{oid}}}}}}""",
            dict(o=owner, r=name, b=self.branch),
        )["repository"]["mergeQueue"]
        if queue is None:
            raise Ineligible("The protected merge queue is unavailable")
        entries = queue["entries"]["nodes"]
        return entries[0] if entries else None

    def preview_conflict(self, predecessor, tip):
        head = (predecessor.get("headCommit") or {}).get("oid")
        if not head:
            return False
        if not self.preview or self.preview[:2] != (head, tip):
            self.fetch_commits([head])
            result = self.repo.run("merge-tree", "--write-tree", head, tip, check=False)
            if result.returncode not in (0, 1):
                raise RuntimeError("Could not preview the native queue commit")
            conflict = result.returncode == 1
            if conflict:
                write_json(
                    self.repo.path
                    / "lit-state"
                    / "queue-conflicts"
                    / f"{head}-{tip}.json",
                    dict(
                        predecessor=predecessor["pullRequest"]["number"],
                        predecessor_head=head,
                        batch_head=tip,
                        git_merge=result.stdout.decode("utf8", errors="replace"),
                    ),
                )
            self.preview = (head, tip, conflict)
        return self.preview[2]

    def admit_checked(self, refs, lock, record, pr, removal):
        number, tip = pr["number"], record["tip"]
        predecessor = self.queue_boundary()
        expected = self.staged_after(record)
        if expected and (not predecessor or predecessor["pullRequest"] != expected or not (predecessor.get("headCommit") or {}).get("oid")):
            return self.wait_reason(number, record, f"waiting for native predecessor #{expected['number']}")
        if predecessor and self.preview_conflict(predecessor, tip):
            return self.wait_reason(
                number,
                record,
                f"overlap with native PR #{predecessor['pullRequest']['number']}; keeping the checked batch together",
            )
        if removal:
            if predecessor and not predecessor.get("headCommit"):
                return self.wait_reason(
                    number,
                    record,
                    "waiting for the preceding native entry to acquire a test commit",
                )
            boundary = (
                predecessor["headCommit"]["oid"] if predecessor else refs[self.target]
            )
            retry = record.get("conflict_retry", {})
            event = removal["id"]
            if retry.get("event") != event:
                if retry.get("boundary") == boundary:
                    print(
                        f"Native queue rejected batch #{number} twice on the same boundary; returning its sources for review.",
                        flush=True,
                    )
                    self.plan_close(
                        lock, record, record["members"], record["remaining"]
                    )
                    return True
                updated = dict(
                    record, conflict_retry=dict(event=event, boundary=boundary)
                )
                self.push([(self.active, lock, self.record(updated, lock))])
                return True
        if expected and not record.get("stacked"):
            # Only a flight that was queued behind another can have a failure that is not its own.
            self.push([(self.active, lock, self.record(dict(record, stacked=True), lock))])
        enqueue(pr["id"], tip)
        print(f"Enqueued batch #{number} on its exact head.", flush=True)
        return False

    def plan_close(self, lock, record, remove, pending, reject=()):
        # Persist the split before closing. A second coordinator or a restart can
        # finish the same transition without returning healthy sources by mistake.
        # `reject` names sources proven red at these heads; finish records them.
        plan = dict(remove=remove, pending=pending)
        if reject:
            plan["reject"] = list(reject)
        next_record = dict(record, closing=plan)
        self.push([(self.active, lock, self.record(next_record, lock))])

    def labelled(self, label):
        """Open PRs into this branch carrying the label, oldest first: the batcher's readiness signal."""
        rows = github.rest_pages(
            f"repos/{self.repository}/issues",
            dict(state="open", labels=label, sort="created", direction="asc"),
        )
        numbers = []
        for row in rows:
            if not isinstance(row, dict) or type(row.get("number")) is not int:
                raise github.GitHubError("Expected an issue number")
            if "pull_request" in row:
                numbers.append(row["number"])
        return numbers

    def take_over(self, numbers, label):
        """The label hands a PR to lit, so lit owns its merge. Turn off native auto-merge on a
        labelled PR that GitHub has not queued yet; one already in the queue is left to finish."""
        for n, (pr, _) in pull_many(self.repository, numbers).items():
            if (
                not pr
                or not pr["autoMergeRequest"]
                or pr["isInMergeQueue"]
                or pr["state"] != "OPEN"
                or pr["baseRefName"] != self.branch
                or pr["isCrossRepository"]
                or (pr.get("headRepository") or {}).get("nameWithOwner") != self.repository
            ):
                continue
            disable_auto_merge(pr["id"])
            github.rest(
                "POST",
                f"repos/{self.repository}/issues/{n}/comments",
                body=dict(body=TAKEOVER_NOTE.format(label=label)),
            )
            print(f"Took over #{n}: turned off its auto-merge so lit can batch it.", flush=True)

    def bring_up_to_date(self, numbers):
        """Bring each labelled PR whose required check has not passed or failed at its head yet,
        and whose head lacks the branch's tip, up to date with the branch (GitHub's update-branch),
        so the check starts over on the tree a direct landing would put on the branch. A check already
        running on such an update is left to finish: lit restarts a running check once per pushed
        revision, and a PR that goes green behind the branch is tested again in a batch.

        With --direct-drift none only one PR lands directly per tip of the branch, so an update pays
        only for a PR that could land alone: no batch is in the air, and no other labelled PR is still
        in the running (open, not a draft, on this branch and repository, not in conflict, not sent back,
        its required check not failed). The others are left: a batch tests them on the branch anyway."""
        refs = self.refs()
        target = refs.get(self.target)
        if not target:
            return
        sources = pull_many(self.repository, numbers)
        pending, running_for = [], 0
        for n, (pr, _) in sources.items():
            head = (pr or {}).get("headRefOid") or ""
            status = pr and trusted_status(self.repository, pr, head, self.context)
            if (
                not pr
                or len(head) != 40
                or pr["state"] != "OPEN"
                or pr["isDraft"] is not False
                or pr["baseRefName"] != self.branch
                or pr["isCrossRepository"] is not False
                or (pr.get("headRepository") or {}).get("nameWithOwner") != self.repository
                or head == refs.get(reject_ref(n))
                or (status or {}).get("state") in ("FAILURE", "ERROR")
            ):
                continue
            dirty = pr.get("mergeStateStatus") == "DIRTY"
            running_for += not dirty
            if head == refs.get(pin_ref(n)) or (status or {}).get("state") == "SUCCESS":
                continue
            pending.append((n, head, dirty, (status or {}).get("state") == "PENDING"))
        # Keep the same fetch hints as the binary, checking ancestry individually here.
        heads = [head for _, head, dirty, _ in pending if not dirty]
        fetched = False
        if len(heads) > 1:
            try:
                self.fetch_commits([target, *heads])
                fetched = True
            except (RuntimeError, Ineligible, subprocess.CalledProcessError):
                pass
        flight = None
        if self.exact and running_for == 1 and pending and self.active in refs:
            tip = self.state(refs[self.active]).get("tip")
            flight = tip and tip[:12]
        shared = self.exact and running_for > 1
        left = []
        for n, head, dirty, running in pending:
            if dirty:
                print(f"Left #{n} behind {self.branch}: it conflicts with {self.branch}, so GitHub cannot update it.", flush=True)
                continue
            try:
                if not fetched:
                    self.fetch_commits([target, head])
            except (RuntimeError, Ineligible, subprocess.CalledProcessError) as error:
                print(f"Could not read #{n} to bring it up to date with {self.branch}: {error}", flush=True)
                continue
            if self.repo.run("merge-base", "--is-ancestor", target, head, check=False).returncode == 0:
                continue
            if running and self.is_update_from(head, target):
                print(
                    f"Left #{n} behind {self.branch}: its {self.context} is already running on an update from "
                    f"{self.branch}. It is tested again in a batch if it goes green behind.",
                    flush=True,
                )
                continue
            if shared or flight:
                left.append(f"#{n}")
                continue
            try:
                github.rest("PUT", f"repos/{self.repository}/pulls/{n}/update-branch", body=dict(expected_head_sha=head))
            except github.GitHubError as error:
                print(f"Left #{n} behind {self.branch}: GitHub would not update it ({error}).", flush=True)
                continue
            print(
                f"Brought #{n} up to date with {self.branch} at {target[:12]}: "
                f"its {self.context} now runs on the tree that would land.",
                flush=True,
            )
        if left:
            named = ", ".join(left)
            if flight:
                why = f"batch {flight} is in the air, so it cannot land alone."
            elif len(left) == 1:
                why = f"it shares a batch, which tests it on {self.branch}."
            else:
                why = f"they share a batch, which tests them on {self.branch}."
            print(f"Left {named} behind {self.branch}: {why}", flush=True)

    def is_update_from(self, head, target):
        """Whether a head is itself an update from the branch: a merge with a parent already on the tip."""
        parents = self.repo.out("rev-list", "--parents", "-n", "1", head).split()[1:]
        return len(parents) > 1 and any(
            self.repo.run("merge-base", "--is-ancestor", parent, target, check=False).returncode == 0
            for parent in parents
        )

    def tick(self, label):
        """One pass of the batcher: pin every ready labelled PR, then move the intake as far as
        it can go without waiting. A scheduler (cron, a CI trigger) calls this again later."""
        numbers = self.labelled(label)
        self.release_unlabelled(numbers, label)
        if numbers:
            self.take_over(numbers, label)
            if self.freshen:
                self.bring_up_to_date(numbers)
            self.scout, self.pending = True, []
            try:
                self.register(numbers)
            except Ineligible as reason:
                print(f"Nothing new to pin: {reason}", flush=True)
            finally:
                self.scout = False
        else:
            print(f"No open PRs carry the {label!r} label.", flush=True)
        self.scan = label, set(numbers)
        try:
            self.drain(wait=False)
        finally:
            self.scan = None
            self.pending = []

    def drain(self, wait=True):
        for attempt in range(4):
            try:
                return self._drain(wait)
            except (RuntimeError, subprocess.CalledProcessError, OSError) as error:
                if attempt == 3:
                    raise
                print(
                    f"Re-reading the durable intake after a failed operation: {error}",
                    flush=True,
                )
                time.sleep(2**attempt)

    def start_parallel(self, refs, lock, record, parallel):
        groups = record["remaining"]
        active = {n for n, _ in record["members"]}
        suspects = [member for group in [record["members"], *groups] for member in group]
        held = {n for n, _ in suspects}
        base = refs[self.target]
        roots = {h for r, h in refs.items() if r.startswith(("refs/heads/lit/rejected/", "refs/heads/lit/prior-rejections/"))}
        roots.update(h for _, h in suspects)
        self.fetch_commits([base, *sorted(roots)])
        ancestry = {h: set(self.repo.out("rev-list", h, "^" + base).splitlines()) for h in roots}
        rejected = set().union(*(ancestry[h] for r, h in refs.items()
                                 if r.startswith(("refs/heads/lit/rejected/", "refs/heads/lit/prior-rejections/"))))
        pins = sorted((int(m[1]), h) for r, h in refs.items()
                      if (m := re.fullmatch(r"refs/heads/lit/ready/([1-9]\d*)", r)))
        candidates = [m for m in pins if m[0] not in held] + [m for group in groups for m in group]
        base = refs[self.target]
        for n, head in candidates:
            if refs.get(pin_ref(n)) != head or n in active:
                continue
            self.fetch_commits([base, head])
            commits = set(self.repo.out("rev-list", head, "^" + base).splitlines())
            if not commits.isdisjoint(rejected) or any(not commits.isdisjoint(ancestry[oid]) for other, oid in suspects if other != n):
                continue
            prepared = self.assemble(refs, [(n, head)], 1, "one independent source while the suspect rounds run")
            if not prepared:
                continue
            remaining = [[m for m in group if tuple(m) != (n, head)] for group in groups]
            updated = dict(record, remaining=[g for g in remaining if g])
            primary, self.active = self.active, parallel
            try:
                self.claim(refs, *prepared, isolated_sibling=n in held, guard=[(primary, lock, self.record(updated, lock))])
            finally:
                self.active = primary
            return True
        return False

    def prune(self, refs, groups, record):
        """The suspect groups without the members whose pin moved or was dropped (a new push, or
        readiness withdrawn). A member that left may be the cause that split the groups, so the
        rest then retry together, in rounds of at most the batch limit; a round that goes red
        is split again."""
        kept = [[m for m in group if refs.get(pin_ref(m[0])) == m[1]] for group in groups]
        left = [m for group in groups for m in group if refs.get(pin_ref(m[0])) != m[1]]
        if not left:
            return groups
        pooled = pool([g for g in kept if g], batch_limit(self.max_batch, record))
        count = sum(len(g) for g in pooled)
        names = ", ".join(f"#{n}" for n, _ in left)
        print(
            f"Suspect {names} left isolation (new push or readiness withdrawn); the other {count} suspects "
            f"retry together in {len(pooled)} round{'' if len(pooled) == 1 else 's'}.",
            flush=True,
        )
        return pooled

    def release_unlabelled(self, labelled, label):
        """Lets go of the pins of PRs that no longer carry the label: their readiness was withdrawn.
        Preserve named and older flights without a recorded label, and leave replacement heads alone."""
        if self.original_prs_only:
            return
        refs = self.refs()
        aboard = set()
        for lane in (self.active, "refs/heads/lit/parallel/" + self.branch):
            if lane not in refs:
                continue
            record = self.state(refs[lane])
            if "originals" in record:
                return
            origin = record.get("ready_label")
            if origin is not None and origin != label:
                raise Ineligible("Resume the batch with its original readiness label")
            for n, h in record.get("members", ()):
                if origin is None or refs.get(pin_ref(n)) != h:
                    aboard.add(n)
        labelled = set(labelled)
        gone = [(n, h) for n, h in self.pinned_ready(refs, aboard) if n not in labelled]
        if not gone:
            return
        self.push([(pin_ref(n), h, "") for n, h in gone])
        for n, h in gone:
            print(f"Released #{n} at {h[:12]}: it no longer carries the {label!r} label.", flush=True)

    def successor_record(self, companion):
        """The record of the flight stacked behind the active one, or None (an isolated sibling is not one)."""
        record = self.companion_record(companion) if self.stack_depth else None
        return record if record and "successor_of" in record and "tip" in record else None

    def staged_after(self, record):
        if self.active.startswith("refs/heads/lit/parallel/"):
            return record.get("successor_of")

    def start_successor(self, refs, lock, record, number):
        parallel = "refs/heads/lit/parallel/" + self.branch
        if self.active == parallel or parallel in refs:
            return False
        fresh = self.pinned_ready(refs, {n for n, _ in record["members"]})
        prepared = (
            self.assemble(refs, fresh, batch_limit(self.max_batch, record), f"stacked behind flight {record['tip'][:12]} (#{number}) at depth 1; {limit_note(self.max_batch, record)}")
            if fresh else None
        )
        if not prepared:
            return False
        primary, self.active = self.active, parallel
        try:
            previous = dict(headRefOid=record["tip"], number=number)
            self.claim(refs, *prepared, successor_of=previous, guard=[(primary, lock, self.record(record, lock))])
        finally:
            self.active = primary
        print(f"Prepared batch {prepared[1][:12]} behind native PR #{number}.", flush=True)
        if self.flight_board:
            print(
                f"Flight board [{self.branch}] | flight {prepared[1][:12]} | lands with flight {record['tip'][:12]}, behind it (depth 1)",
                flush=True,
            )
        return True

    def advance_parallel(self, refs, parallel, lock, primary_lock, primary_record):
        record = self.state(lock)
        if "members" not in record and not record.get("remaining"):
            # Up to v0.1.28 a landing could leave its red counts here. The lane is empty.
            self.push([(parallel, lock, "")])
            return True
        if "successor_of" in record and "tip" not in primary_record:
            pending = primary_record.get("remaining")
            if pending:
                record = dict(record, remaining=pending, fresh=True)
                if "closing" in record:
                    record["closing"] = dict(record["closing"], pending=pending)
            if "red" in primary_record:
                record = dict(record, red=primary_record["red"])
            self.push([(self.active, primary_lock, self.record(record, lock)), (parallel, lock, "")])
            return True
        if ("successor_of" not in record and len(record["members"]) != 1) or record["remaining"]:
            raise Ineligible("Invalid parallel singleton record")
        primary, limit = self.active, self.max_batch
        self.peer = primary_record
        self.active, self.max_batch = parallel, 1
        try:
            return self.advance(refs, lock, record)
        finally:
            self.active, self.max_batch, self.peer = primary, limit, None

    def independent_fresh(self, refs, peer, fresh):
        """Keep both directions of parallel admission independent outside the target."""
        base = refs[self.target]
        self.fetch_commits([base, peer, *(h for _, h in fresh)])
        shared = set(self.repo.out("rev-list", peer, "^" + base).splitlines())
        if shared:
            # Parents first, so descendants of shared commits inherit the mark.
            heads = "".join(h + "\n" for _, h in fresh).encode("ascii")
            history = self.repo.out("rev-list", "--parents", "--topo-order", "--reverse",
                                    "^" + base, "--stdin", data=heads)
            for row in history.splitlines():
                head, *parents = row.split()
                if not shared.isdisjoint(parents):
                    shared.add(head)
        return [(n, h) for n, h in fresh if h != peer and h not in shared]

    def _drain(self, wait=True):
        # With wait=False this returns where it would sleep; the next call resumes from the refs.
        while True:
            refs = self.refs()
            lock = refs.get(self.active, "")
            record = self.state(lock) if lock else {}
            parallel = "refs/heads/lit/parallel/" + self.branch
            companion = refs.get(parallel)
            if companion and self.original_prs_only:
                raise Ineligible("A parallel wrapper is active. Withdraw its admission before submitting originals.")
            peer_error = None
            if companion:
                try:
                    if self.advance_parallel(refs, parallel, companion, lock, record):
                        continue
                except (ValueError, KeyError, RuntimeError, OSError, subprocess.SubprocessError) as why:
                    print(f"Parallel lane held: {why}", flush=True)
                    peer_error = why
            if (
                self.original_prs_only
                and "tip" in record
                and not record.get("individual")
            ):
                raise Ineligible(
                    "An older wrapper is active. Withdraw its admission before submitting originals."
                )
            if "originals" in record or (
                self.original_prs_only and "tip" not in record
            ):
                moved = self.drain_originals(refs, lock, record)
                if not moved:
                    return
                if moved == "waiting":
                    if not wait:
                        print("Original PRs are still in GitHub's queue; the next pass resumes.", flush=True)
                        return
                    time.sleep(2)
                continue
            if "tip" in record:
                peer = self.peer = self.companion_record(companion)
                try:
                    advanced = self.advance(refs, lock, record)
                finally:
                    self.peer = None
                if not advanced:
                    # A group seen by this advance rules out a direct landing for this pass.
                    if not companion and not self.group_seen and self.overtake(refs, lock, record):
                        continue
                    if not companion and record.get("isolating"):
                        try:
                            if self.start_parallel(refs, lock, record, parallel):
                                continue
                        except Ineligible as why:
                            print(f"Parallel lane held: {why}", flush=True)
                    if not wait:
                        self.in_flight(refs, record, parallel=peer)
                        print(f"Batch {record['tip'][:12]} is still being checked; the next pass resumes.", flush=True)
                        return
                    time.sleep(30)
                continue
            if not companion and self.overtake(refs, lock, record):
                continue
            groups = self.prune(refs, record.get("remaining", []), record)
            # The last suspect may have left. Never fall through to all pins while a peer is busy.
            if companion and not groups:
                if not wait:
                    return
                if peer_error:
                    raise peer_error
                time.sleep(2)
                continue
            # The PR in the parallel lane is taken. One that lit cannot read could be any.
            peer = self.companion_record(companion) or {}
            taken = peer.get("members") if companion else []
            if companion and (not peer.get("tip") or not isinstance(taken, list) or len(taken) != 1):
                taken = None
            if taken is not None and groups and not record.get("after_fresh"):
                # Alternate: a ready PR that never failed goes before the next suspect group.
                suspects = {n for group in [*groups, taken] for n, _ in group}
                fresh = self.pinned_ready(refs, exclude=suspects)
                if fresh and taken:
                    try:
                        fresh = self.independent_fresh(refs, taken[0][1], fresh)
                    except (ValueError, KeyError, RuntimeError, OSError, subprocess.SubprocessError) as why:
                        print(f"Fresh round held: {why}", flush=True)
                        fresh = []
                prepared = (
                    self.assemble(refs, fresh, batch_limit(self.max_batch, record), limit_note(self.max_batch, record),
                                  sized=True)
                    if fresh else None
                )
                if prepared:
                    self.claim(refs, *prepared, remaining=groups, red=record.get("red"), fresh=True,
                               displaced=record.get("displaced", ()), silent=record.get("silent", 0))
                    continue
            if groups:
                prepared = self.assemble(refs, groups[0], None, "re-testing a suspect group")
            else:
                prepared = self.assemble(
                    refs, None, batch_limit(self.max_batch, record), limit_note(self.max_batch, record), True, True
                )
            if prepared:
                self.claim(refs, *prepared, remaining=groups[1:], red=record.get("red"), isolating=bool(groups),
                           displaced=record.get("displaced", ()), silent=record.get("silent", 0))
            elif groups:
                self.finish(refs, lock, record, pending=groups[1:])
            elif self.boarding_hold:
                self.boarding_hold = False
                return
            else:
                print("No eligible source requests remain.", flush=True)
                return


def main(
    argv=None, *, repository, branch="main", context, original_prs_only=False, max_batch=None,
    direct_context=None, boarding_window=0, flight_board=True, flight_notes=False, stack_depth=0,
    direct_drift="files",
):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo-dir",
        type=Path,
        default=Path.home() / ".cache" / "lit" / repository / (branch + ".git"),
    )
    cmd = parser.add_subparsers(dest="action", required=True)
    ready = cmd.add_parser(
        "ready", help="Register ready source revisions and drain the intake"
    )
    ready.add_argument("numbers", nargs="+", type=int)
    drain = cmd.add_parser("drain", help="Resume admission from the durable Git refs")
    drain.add_argument(
        "--no-wait",
        action="store_true",
        help="Return instead of sleeping while GitHub checks a batch; call again to resume",
    )
    tick = cmd.add_parser(
        "tick",
        help="Batcher pass: pin every ready PR carrying --label, then drain without waiting",
    )
    tick.add_argument("--label", default="lit-ready")
    tick.add_argument(
        "--freshen",
        action="store_true",
        help="Bring labelled PRs whose required check has not passed yet up to date with the branch first",
    )
    tick.add_argument(
        "--early-boarding",
        action="store_true",
        help="Batch a labelled PR while its required check still runs; the batch lands once both have passed",
    )
    withdraw = cmd.add_parser("withdraw", help="Withdraw an exact source request")
    withdraw.add_argument("number", type=int)
    withdraw.add_argument("head")
    report = cmd.add_parser(
        "report", help="Count protected workflow attempts for a landed batch"
    )
    report.add_argument("number", type=int)
    report.add_argument(
        "--since", help="Earlier admission-window start (ISO time with offset)"
    )
    args = parser.parse_args(argv)
    repo = Repo(args.repo_dir)
    if not repo.path.exists():
        repo.path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "--bare", "--quiet", repo.path], check=True)
    if repo.out("rev-parse", "--is-bare-repository") != "true":
        parser.error("--repo-dir must be a dedicated bare repository")
    api = Intake(
        repository, branch, context, repo, original_prs_only=original_prs_only, max_batch=max_batch,
        direct_context=direct_context, boarding=boarding_window * 60, flight_board=flight_board, flight_notes=flight_notes,
        stack_depth=stack_depth, exact=direct_drift == "none", freshen=getattr(args, "freshen", False),
        early=getattr(args, "early_boarding", False),
    )
    if args.action == "withdraw":
        if not re.fullmatch(r"[0-9a-f]{40}", args.head):
            parser.error("withdraw requires the exact 40-hex source head")
        api.push([(pin_ref(args.number), args.head, "")])
        return
    if args.action == "report":
        found = github.rest("GET", f"repos/{repository}/pulls/{args.number}")
        pr = dict(
            createdAt=found["created_at"],
            headRefOid=found["head"]["sha"],
            headRefName=found["head"]["ref"],
            baseRefName=found["base"]["ref"],
        )
        if pr["baseRefName"] != branch:
            parser.error("Batch targets a different branch")
        refs = api.refs()
        repo.run(
            "fetch",
            "--quiet",
            "--no-tags",
            api.url,
            refs[api.target],
            f"refs/pull/{args.number}/head",
        )
        members = manifest(repo, pr["headRefName"], pr["headRefOid"], refs[api.target])
        print(
            json.dumps(
                audit(
                    repository,
                    args.number,
                    [n for n, _ in members],
                    args.since or pr["createdAt"],
                    heads=dict(members),
                    context=context,
                ),
                indent=2,
            )
        )
        return
    try:
        if args.action == "tick":
            api.tick(args.label)
            return
        if args.action == "ready":
            api.register(args.numbers)
        api.drain(wait=not getattr(args, "no_wait", False))
    except UncertainPush as error:
        raise SystemExit(str(error)) from None
