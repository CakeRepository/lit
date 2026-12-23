"""Read-only verification shared by the intake client and the protected merge check."""

from dataclasses import dataclass, field
from datetime import datetime
import re
import time

from . import github


PREFIX = "codex/ci/lit-v1/"
OID = r"[0-9a-f]{40}"
PULL_FIELDS = """fragment LitSource on PullRequest {
 id number state isDraft isCrossRepository headRefOid headRefName
 baseRefName mergeStateStatus reviewDecision isInMergeQueue mergeQueueEntry{position state headCommit{oid}} author{login}
 reviewThreads(first:100){nodes{isResolved} pageInfo{hasNextPage endCursor}}
 headRepository{nameWithOwner} mergeCommit{oid} autoMergeRequest{enabledAt}
 commits(last:1){nodes{commit{oid status{contexts{context state createdAt creator{login} targetUrl}}}}}
 }"""


class Ineligible(ValueError):
    """The pinned source no longer qualifies for this submission."""


class SourceResolution(Ineligible):
    def __init__(self, number):
        self.number = number
        super().__init__(
            "Source merge needs an author resolution or contains extra changes"
        )


def graphql(query, variables):
    result = github.graphql(query, variables, raise_on_errors=False)
    if result.get("errors") or not result.get("data"):
        raise RuntimeError("GitHub could not verify intake state")
    return result["data"]


def pin_ref(number):
    return f"refs/heads/lit/ready/{number}"


def reject_ref(number):
    return f"refs/heads/lit/rejected/{number}"


# Right after the branch moves, GitHub answers UNKNOWN for open PRs while it recomputes whether they
# can merge. Such a PR is read again up to this many times, this many seconds apart.
SETTLE_READS, SETTLE_PAUSE = 6, 5


def settle(repository, sources, context):
    """`sources` ({number: (pr, pin)}) after reading again those only GitHub's recomputation may
    hold back: open, not a draft, merge state UNKNOWN and the required status passed on the head. A
    check still running is never waited for: a push starts a pass too, and the pushed PR reads UNKNOWN
    then. What is still UNKNOWN after the last read is returned as it is."""
    for _ in range(SETTLE_READS):
        unknown = sorted(
            n
            for n, (pr, _) in sources.items()
            if pr
            and pr.get("state") == "OPEN"
            and pr.get("isDraft") is False
            and pr.get("mergeStateStatus") == "UNKNOWN"
            and (trusted_status(repository, pr, pr["headRefOid"], context) or {}).get("state") == "SUCCESS"
        )
        if not unknown:
            break
        named = ", ".join(f"#{n}" for n in unknown)
        print(f"GitHub is still working out whether {named} can merge; reading them again in {SETTLE_PAUSE}s.", flush=True)
        time.sleep(SETTLE_PAUSE)
        sources.update(pull_many(repository, unknown))
    return sources


def pull_many(repository, numbers):
    """Read every source and its pin, bounding request size independently of batch size."""
    owner, name = repository.split("/")
    numbers = list(dict.fromkeys(numbers))
    if any(type(n) is not int or not 1 <= n < 2**31 for n in numbers):
        raise Ineligible("Invalid source PR number")
    result = {}
    for start in range(0, len(numbers), 25):
        group = numbers[start : start + 25]
        fields = " ".join(
            f"p{n}:pullRequest(number:{n}){{...LitSource}} "
            f'r{n}:ref(qualifiedName:"{pin_ref(n)}"){{target{{oid}}}}'
            for n in group
        )
        data = graphql(
            "query($owner:String!,$repo:String!){repository(owner:$owner,name:$repo){"
            + fields
            + "}} "
            + PULL_FIELDS,
            dict(owner=owner, repo=name),
        )["repository"]
        for n in group:
            pr, ref = data[f"p{n}"], data[f"r{n}"]
            if pr is not None:
                if pr["number"] != n:
                    raise Ineligible("Unexpected source PR in GitHub response")
                pr["unresolvedReview"] = has_unresolved_review(owner, name, pr)
            result[n] = pr, ref["target"]["oid"] if ref else None
    return result


def has_unresolved_review(owner, name, pr):
    threads = pr.pop("reviewThreads")
    while True:
        if any(not t["isResolved"] for t in threads["nodes"]):
            return True
        page = threads["pageInfo"]
        if not page["hasNextPage"]:
            return False
        next_pr = graphql(
            """query($o:String!,$r:String!,$n:Int!,$after:String!){
              repository(owner:$o,name:$r){pullRequest(number:$n){headRefOid
              reviewThreads(first:100,after:$after){nodes{isResolved} pageInfo{hasNextPage endCursor}}}}}""",
            dict(o=owner, r=name, n=pr["number"], after=page["endCursor"]),
        )["repository"]["pullRequest"]
        if not next_pr or next_pr["headRefOid"] != pr["headRefOid"]:
            raise Ineligible("Source changed while reading its review threads")
        threads = next_pr["reviewThreads"]


def pull(repository, number):
    return pull_many(repository, [number])[number]


def trusted_status(repository, pr, head, context):
    commit = pr["commits"]["nodes"][-1]["commit"]
    if commit["oid"] != head:
        return None
    return next(
        (
            s
            for s in (commit.get("status") or {}).get("contexts", [])
            if s["context"] == context
            and (s.get("creator") or {}).get("login") == "github-actions"
            and re.fullmatch(
                re.escape("https://github.com/" + repository + "/actions/runs/")
                + r"[1-9]\d*",
                s.get("targetUrl") or "",
            )
        ),
        None,
    )


def eligibility(repository, branch, pr, head, context):
    if not pr or pr["state"] != "OPEN" or pr["isDraft"] or pr["baseRefName"] != branch:
        return "source is closed, draft, missing, or retargeted"
    if (pr.get("headRepository") or {}).get("nameWithOwner") != repository or pr[
        "isCrossRepository"
    ]:
        return "source is from another repository"
    if pr["headRefName"].startswith((PREFIX, "lit/")) or pr["headRefOid"] != head:
        return "source revision changed or is an intake branch"
    if pr["unresolvedReview"]:
        return "source has unresolved review threads"
    if pr["isInMergeQueue"] or pr["autoMergeRequest"]:
        return "source already has an individual merge request"
    if (
        pr["reviewDecision"] not in (None, "APPROVED")
        or pr["mergeStateStatus"] != "CLEAN"
    ):
        # GitHub's page offers to merge an UNSTABLE one.
        why = (": a check that the branch does not require has failed or is not over yet"
               if pr["mergeStateStatus"] == "UNSTABLE" else "")
        return f"source review or branch requirements are incomplete ({pr['mergeStateStatus']}{why})"
    status = trusted_status(repository, pr, head, context)
    if not status:
        return ("required status is missing or unsuccessful on the pinned commit: no workflow of this repository "
                f"posted the commit status `{context}` there, and a job of that name is none (ask for one as `job:NAME`)")
    if status.get("state") != "SUCCESS":
        return "required status is missing or unsuccessful on the pinned commit"
    return None


PENDING_FRESH = 3600  # a pending status older than this is stuck, not close


def awaiting_check(repository, pr, head, context, reason, now):
    """True when `reason` (from `eligibility`) is all that keeps this PR from a batch, its merge
    state is BLOCKED or UNSTABLE (not DIRTY or BEHIND) and its required check began running under
    an hour ago and has not failed: soon it may be ready."""
    if not reason or not reason.startswith("source review or branch requirements are incomplete"):
        return False
    if pr["mergeStateStatus"] not in ("BLOCKED", "UNSTABLE") or pr["reviewDecision"] not in (None, "APPROVED"):
        return False
    status = trusted_status(repository, pr, head, context) or {}
    if status.get("state") not in ("PENDING", "EXPECTED"):
        return False
    try:
        return 0 <= (now - datetime.fromisoformat(status["createdAt"])).total_seconds() < PENDING_FRESH
    except (KeyError, TypeError, ValueError):
        return False


def boards(now, repository, pr, head, context, reason):
    """Whether a batch may take this PR although `reason` speaks against it: its required check is still running, and
    the batch lands only once that has passed too. `now` is None without --early-boarding: never then."""
    return now is not None and awaiting_check(repository, pr, head, context, reason, now)


def verify_sources(repository, branch, members, context):
    """When each member's required check passed. Ineligible when one may not land."""
    return aboard(repository, branch, members, context)[0]


def aboard(repository, branch, members, context, now=None):
    """When the required check passed on each member of a batch, and the members on which it still runs. Ineligible when
    one may not be in a batch at all."""
    if not members:
        raise Ineligible("A batch needs at least one pinned source")
    sources = pull_many(repository, (n for n, _ in members))
    green, running = {}, []
    for number, head in members:
        pr, pin = sources[number]
        if pin != head:
            raise Ineligible(f"#{number} readiness was withdrawn or replaced")
        reason = eligibility(repository, branch, pr, head, context)
        if reason and boards(now, repository, pr, head, context, reason):
            running.append(number)
            continue
        if reason:
            raise Ineligible(f"#{number}: {reason}")
        green[number] = trusted_status(repository, pr, head, context)["createdAt"]
    return green, running


def batch_name(base, tip):
    return f"{PREFIX}{base}/{tip}"


def listed_checks(repository, commit, number):
    """The checks that GitHub lists on `commit`, each with whether PR `number` has to pass it."""
    owner, name = repository.split("/")
    rows, after, cursors = [], None, set()
    while True:
        data = graphql("""query AirGuard($o:String!,$r:String!,$oid:GitObjectID!,$n:Int!,$after:String){
  repository(owner:$o,name:$r){object(oid:$oid){... on Commit{statusCheckRollup{
    contexts(first:100,after:$after){pageInfo{hasNextPage endCursor} nodes{
    ... on CheckRun{name isRequired(pullRequestNumber:$n) status conclusion startedAt completedAt detailsUrl}
    ... on StatusContext{context isRequired(pullRequestNumber:$n) state createdAt targetUrl}}}}}}}}""",
                       dict(o=owner, r=name, oid=commit, n=number, after=after))
        page = (((data.get("repository") or {}).get("object") or {}).get("statusCheckRollup") or {}).get("contexts")
        if not page:
            return rows
        rows += page["nodes"]
        info = page.get("pageInfo") or {}
        if info.get("hasNextPage") is not True:
            return rows
        after = info["endCursor"]
        if after in cursors:
            raise ValueError("Repeated check cursor")
        cursors.add(after)


def stands(row):
    """How a check of a commit stands: its conclusion, or else its status."""
    return row.get("conclusion") or row.get("state") or row.get("status") or ""


def lost_check(rows):
    """The first of `rows` that failed although the branch requires it: its name, and a status with
    the page of its run. None when there is none."""
    lost = {}
    for row in rows:
        name = row.get("context") or row.get("name")
        if not name or row.get("isRequired") is not True:
            continue
        red, page = lost.get(name, (True, (row.get("targetUrl") or row.get("detailsUrl") or "").split("/job/")[0]))
        lost[name] = red and stands(row) in ("FAILURE", "ERROR", "TIMED_OUT"), page
    return next(((name, dict(targetUrl=page)) for name, (red, page) in sorted(lost.items()) if red), None)


@dataclass
class Air:
    """What the checks of a commit show so far."""
    moved: str | None = None  # when one of them last began or ended
    longest: int = 0  # how many seconds the one took that took longest, of those the commit cannot land without
    open: bool = False  # one that GitHub lists on the commit itself is not over
    # A run of this repository has to say more about one that the commit cannot land without: the
    # status that it posted is pending, or its check ended with no answer.
    owed: bool = False
    red: dict = field(default_factory=dict)  # the failed ones, and whether the commit cannot land without them
    runs: set = field(default_factory=set)  # that post the statuses which the commit cannot land without

    def add(self, name, state, start, end, needed):
        state = state.upper()
        if state in ("FAILURE", "ERROR", "TIMED_OUT"):
            self.red[name] = self.red.get(name, False) or needed
        elif state not in ("IN_PROGRESS", "SUCCESS"):
            return  # Queued, skipped or cancelled: nothing that a retry repeats.
        self.moved = max([t for t in (self.moved, start, end) if t], default=None)
        if not needed:
            return
        try:
            took = datetime.fromisoformat(end) - datetime.fromisoformat(start)
            self.longest = max(self.longest, int(took.total_seconds()))
        except (TypeError, ValueError):
            pass


def checks_in_the_air(repository, commit, number, asked):
    """What the checks of `commit` show: those GitHub lists on it for PR `number`, and the jobs of the
    runs its statuses name. A workflow that tests a commit from outside and posts a status keeps them
    there. `asked` are the statuses that lit itself waits for."""
    air, runs, void = Air(), {}, {}
    for row in listed_checks(repository, commit, number):
        needed = row.get("isRequired") is True
        if "context" in row:
            needed = needed or row["context"] in asked
            pending = stands(row) in ("PENDING", "EXPECTED")
            air.open = air.open or pending
            # The run that posts a pending status is at work.
            state = "IN_PROGRESS" if stands(row) == "PENDING" else stands(row)
            air.add(row["context"], state, row.get("createdAt"), None, needed)
            run = re.fullmatch(re.escape(f"https://github.com/{repository}/actions/runs/") + r"([1-9]\d*)",
                               row.get("targetUrl") or "")
            if run:
                runs[run[1]] = runs.get(run[1], False) or needed
                if needed:
                    air.owed = air.owed or pending
                    air.runs.add(int(run[1]))
        else:
            air.open = air.open or row.get("status") != "COMPLETED"
            air.add(row["name"], stands(row), row.get("startedAt"), row.get("completedAt"), needed)
            if needed:
                void[row["name"]] = void.get(row["name"], True) and stands(row) in ("CANCELLED", "STALE", "STARTUP_FAILURE")
    air.owed = air.owed or any(void.values())
    # Those behind what has to pass come first.
    for run in sorted(runs, key=lambda run: (not runs[run], run))[:3]:
        try:
            jobs = github.rest("GET", f"repos/{repository}/actions/runs/{run}/jobs", dict(per_page=100))["jobs"]
        except (github.GitHubError, OSError, ValueError, KeyError, TypeError):
            continue  # The status itself still says how the run ended.
        for job in jobs:
            air.add(job["name"], stands(job), job.get("started_at"), job.get("completed_at"), runs[run])
    return air


def unfinished_runs(repository, tip):
    """The runs for the commit `tip` that are not over. None where one of them waits for its turn or for
    someone's approval."""
    runs = github.rest("GET", f"repos/{repository}/actions/runs", dict(head_sha=tip, per_page=100))["workflow_runs"]
    if any(run["status"] in ("pending", "waiting") for run in runs):
        return None
    return {run["id"] for run in runs if run["status"] != "completed"}


def at_work(repository, runs):
    """Whether a job of one of `runs` is still to end. A run that never got one is lost."""
    for run in sorted(runs):
        page = github.rest("GET", f"repos/{repository}/actions/runs/{run}/jobs", dict(per_page=100))
        # Those of a run with more than fit on the page may still run.
        if page.get("total_count", 0) > len(page["jobs"]) or any(job["status"] != "completed" for job in page["jobs"]):
            return True
    return False


def failed_queue_check(repository, number, tip, group):
    """A required failure can split a batch while its other jobs are still running."""
    owner, repo = repository.split("/")
    after, cursors, checks = None, set(), {}
    while True:
        data = graphql("""query LitQueueChecks($o:String!,$r:String!,$n:Int!,$after:String){
  repository(owner:$o,name:$r){pullRequest(number:$n){headRefOid
    mergeQueueEntry{position headCommit{oid statusCheckRollup{
      contexts(first:100,after:$after){pageInfo{hasNextPage endCursor} nodes{
        ... on CheckRun{name isRequired(pullRequestNumber:$n) status conclusion checkSuite{app{slug}}}
        ... on StatusContext{context isRequired(pullRequestNumber:$n) state creator{login}}
      }}
    }}}
  }}
}""", dict(o=owner, r=repo, n=number, after=after))
        pr = data["repository"]["pullRequest"] or {}
        entry = pr.get("mergeQueueEntry") or {}
        commit = entry.get("headCommit") or {}
        if (pr.get("headRefOid"), entry.get("position"), commit.get("oid")) != (tip, 1, group):
            return None
        contexts = (commit.get("statusCheckRollup") or {}).get("contexts")
        if not contexts:
            return None
        for row in contexts["nodes"]:
            if row.get("isRequired") is not True:
                continue
            if "name" in row:
                name = row["name"]
                app = ((row.get("checkSuite") or {}).get("app") or {}).get("slug")
                red = app == "github-actions" and row.get("status") == "COMPLETED" and row.get("conclusion") == "FAILURE"
            else:
                name = row["context"]
                red = (row.get("creator") or {}).get("login") == "github-actions" and row.get("state") == "FAILURE"
            checks[name] = checks.get(name, True) and red
        page = contexts["pageInfo"]
        if not page["hasNextPage"]:
            return next((name for name in sorted(checks) if checks[name]), None)
        after = page["endCursor"]
        if not after or after in cursors:
            raise ValueError("Repeated queue check cursor")
        cursors.add(after)


def manifest(repo, name, head, target):
    """Derive membership from the Git graph and reproduce every submitted tree."""
    m = re.fullmatch(re.escape(PREFIX) + f"({OID})/({OID})", name)
    if not m or m[2] != head:
        raise Ineligible("Batch name does not identify its exact commit")
    base = m[1]
    repo.run("merge-base", "--is-ancestor", base, target)
    rows = repo.out(
        "rev-list", "--first-parent", "--reverse", "--parents", base + ".." + head
    )
    parent, chain = base, []
    for line in rows.splitlines():
        fields = line.split()
        if len(fields) != 3 or fields[1] != parent:
            raise Ineligible("Batch history is not a continuous chain of source merges")
        parent = fields[0]
        chain.append(fields)
    if not chain or parent != head:
        raise Ineligible("Empty or incomplete batch")
    members, numbers = [], set()
    for start in range(0, len(chain), 128):
        chunk = chain[start : start + 128]
        commits = repo.objects([oid for oid, _, _ in chunk], b"commit")
        pairs = "".join(f"{left} {right}\n" for _, left, right in chunk)
        # --stdin reports each pair's own clean/conflict flag. Git can exit zero
        # even when one pair conflicts. Bind each result to the submitted tree.
        data = repo.run(
            "merge-tree",
            "--stdin",
            "-z",
            "--no-messages",
            "--name-only",
            data=pairs.encode("ascii"),
        ).stdout
        results = data.split(b"\0\0")
        if results.pop() != b"" or len(results) != len(chunk):
            raise Ineligible("Incomplete Git merge verification")
        for (_, _, source), commit, result in zip(chunk, commits, results, strict=True):
            headers, _, raw_message = commit.partition(b"\n\n")
            tree = headers.split(b"\n", 1)[0].removeprefix(b"tree ")
            if not re.fullmatch(rb"[0-9a-f]{40}", tree) or b"\0" in commit:
                raise Ineligible("Invalid batch commit")
            match = re.fullmatch(
                r"Batch PR #(\d+)\n\nPull-Request: #\1\nPR-Author: [^\n]+\nPR-Head: ("
                + OID
                + r")",
                raw_message.decode("utf8").rstrip("\n"),
            )
            if not match or match[2] != source or int(match[1]) in numbers:
                raise Ineligible("Batch commit does not identify a unique source PR")
            number = int(match[1])
            if result != b"1\0" + tree:
                raise SourceResolution(number)
            numbers.add(number)
            members.append((number, source))
    return members
