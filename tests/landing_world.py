"""A GitHub that keeps state, for driving the real `lit intake` through days of pull requests.

`World` answers the REST and GraphQL calls lit makes from a bare Git remote, a virtual clock and a
model of Actions. A test opens pull requests, lets time pass and runs lit; after every move of the
branch the world checks the promises lit makes:

- the branch only fast-forwards, and ends on a tree that passed every named check as that tree;
- a pull request lands only at its current head, labelled, approved and green on its own.

It follows GitHub where a queue is easily fooled: a pull request's run tests the merge into its
base and reports on its head; a job that needs others shows once they are over; a run started by a
dispatch is missing from a commit's rollup of checks; what a workflow's own token pushes starts no
workflow; a merge state is unknown for a while after every push.

What CI says depends only on the tree under test. Each pull request adds changes/N, which says
`good`, `bad` (fails everywhere), `hang` (never ends), `clash M` or `hang M` (only in a tree that
also holds changes/M), or `document`, which goes with everything. GraphQL queries are parsed and answered field by field, so a query for a
field that is not modelled here fails the test instead of being guessed at. Nothing leaves the
machine.
"""

from dataclasses import dataclass, field, replace
from datetime import datetime, timezone
import heapq
import json
import os
from pathlib import Path
import random
import re
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlsplit

REPO = "owner/repo"
PAGE = f"https://github.com/{REPO}"
START = 1_700_000_000
BATCH = "codex/ci/lit-v1/"
ACTIONS = 15368
IDENTITY = dict(GIT_AUTHOR_NAME="Agent", GIT_AUTHOR_EMAIL="agent@example.com",
                GIT_COMMITTER_NAME="Agent", GIT_COMMITTER_EMAIL="agent@example.com")
WHOLE = dict(hasNextPage=False, endCursor=None)
LAND = "Land on main"  # what GitHub calls the job `land`, which runs lit
FINE = ("SUCCESS", "SKIPPED", "NEUTRAL")  # what GitHub takes for passed


def iso(t):
    return datetime.fromtimestamp(t, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


class Query:
    """Just enough GraphQL to answer lit's documents: aliases, arguments, variables and fragments."""

    def __init__(self, text):
        self.tokens = re.findall(r'"(?:\\.|[^"\\])*"|\.\.\.|[\w-]+|[{}()\[\]:!=$]', text)
        self.at, self.fragments, self.kind, self.root = 0, {}, "query", None
        while self.at < len(self.tokens):
            word = self.take()
            if word == "fragment":
                name = self.take()
                self.at += 2  # on Type
                self.fragments[name] = self.fields()
                continue
            if word == "{":
                self.at -= 1
            else:
                self.kind = word
                if self.tokens[self.at] not in "({":
                    self.take()
                if self.tokens[self.at] == "(":
                    while self.take() != ")":
                        pass
            self.root = self.fields()

    def take(self):
        self.at += 1
        return self.tokens[self.at - 1]

    def fields(self):
        assert self.take() == "{"
        found = []
        while self.tokens[self.at] != "}":
            name = self.take()
            if name == "...":
                name = self.take()
                found.append(("on", self.take(), None, self.fields()) if name == "on" else ("use", name, None, None))
                continue
            alias = name
            if self.tokens[self.at] == ":":
                self.take()
                name = self.take()
            args = {}
            if self.tokens[self.at] == "(":
                self.take()
                while self.tokens[self.at] != ")":
                    key = self.take()
                    self.take()
                    args[key] = self.value()
                self.take()
            sub = self.fields() if self.tokens[self.at] == "{" else None
            found.append((alias, name, args, sub))
        self.take()
        return found

    def value(self):
        token = self.take()
        if token == "$":
            return ("$", self.take())
        if token == "[":
            items = []
            while self.tokens[self.at] != "]":
                items.append(self.value())
            self.take()
            return items
        if token == "{":
            pairs = {}
            while self.tokens[self.at] != "}":
                key = self.take()
                self.take()
                pairs[key] = self.value()
            self.take()
            return pairs
        if token.startswith('"'):
            return json.loads(token)
        return int(token) if token.isdigit() else dict(true=True, false=False, null=None).get(token, token)

    def answer(self, root, variables):
        def bound(v):
            if isinstance(v, tuple):
                return variables[v[1]]
            if isinstance(v, list):
                return [bound(x) for x in v]
            return {k: bound(x) for k, x in v.items()} if isinstance(v, dict) else v

        def shape(value, sub):
            if value is None or isinstance(value, (str, int, float)):
                assert sub is None or value is None, f"{value!r} has no fields"
                return value
            if isinstance(value, list):
                return [shape(v, sub) for v in value]
            assert sub, "an object needs a selection"
            return select(value, sub)

        def join(old, new):  # GraphQL merges a field that is asked for twice
            if isinstance(old, dict) and isinstance(new, dict):
                return {**old, **{k: join(old[k], v) if k in old else v for k, v in new.items()}}
            if isinstance(old, list) and isinstance(new, list):
                return [join(a, b) for a, b in zip(old, new)]
            return new

        def select(obj, fields):
            out = {}
            for alias, name, args, sub in fields:
                if alias == "use":
                    out = join(out, select(obj, self.fragments[name]))
                elif alias == "on":
                    if obj["__typename"] == name:
                        out = join(out, select(obj, sub))
                else:
                    if name not in obj:
                        raise LookupError(f"Field '{name}' doesn't exist on {obj.get('__typename', 'this type')}")
                    value = obj[name]
                    out = join(out, {alias: shape(value(**bound(args)) if callable(value) else value, sub)})
            return out

        return select(root, self.root)


@dataclass
class Job:
    """One job of a workflow."""
    name: str
    seconds: float = 600
    needs: tuple = ()  # it shows up once these are over, and is skipped unless all of them passed
    collects: bool = False  # `if: always()`: it only reports whether its needs went well
    events: tuple = None  # `if:` on the event: skipped for any other
    when: object = None  # (world, tree) -> bool, an `if:` on the content: skipped otherwise
    says: str = "needs.changes.outputs.any == 'true'"  # how the file has `when`; lit cannot work this one out
    idle: str = "SKIPPED"  # what it says when `when` does not hold
    may_fail: object = False  # `continue-on-error`: true, or an expression that comes to true
    later: bool = False  # its workflow file does not have it at first
    flake: float = 0.0
    breaks: object = None  # (world, tree) -> bool: it fails there, even where the other jobs pass
    blind: bool = False  # it does not look at the code, and passes whatever that says
    idles: bool = False  # so does this one, and its workflow file shows that it does nothing
    status: str = None  # it also posts its result as this commit status
    lit: bool = False  # the job that runs lit

    def text(self, needs):
        """What its workflow file says about it."""
        asks = ["always()"] * (self.collects or self.lit)
        asks += [" || ".join(f"github.event_name == '{e}'" for e in self.events)] if self.events else []
        asks += [self.says] if self.when else []
        said = [f"name: {json.dumps(self.name)}", "runs-on: ubuntu-latest"]
        said += [f"needs: [{', '.join(needs)}]"] if needs else []
        said += [f"if: {' && '.join(f'({a})' for a in asks)}"] if asks else []
        said += [f"continue-on-error: {str(self.may_fail).lower()}"] if self.may_fail is True else []
        said += [f"continue-on-error: ${{{{ {self.may_fail} }}}}"] if isinstance(self.may_fail, str) else []
        return said + [f"steps: [{{run: {'echo Nothing to do' if self.idles else 'make'}}}]"]


@dataclass
class Workflow:
    name: str = "CI"
    file: str = "ci.yml"
    jobs: tuple = (Job("test"),)
    on: tuple = ("pull_request", "merge_group")
    branches: tuple = ("main",)  # for `push`; None is every branch
    when: object = None  # (world, tree) -> bool, a path filter: no run at all otherwise
    labels: bool = False  # it also starts for a label, and then skips every job
    alone: bool = False  # `concurrency:`: a run waits, without any job, until those before it are over
    app: int = ACTIONS  # another App's checks belong to no workflow
    calls: dict = None  # the id of each job that calls a workflow, and that workflow
    hears: tuple = None  # `workflow_run:` the workflows whose end starts it

    def place(self, name):
        """The workflow that has the job `name` of this one, and what that calls it."""
        caller, _, inner = name.partition(" / ")
        called = (self.calls or {}).get(caller)
        return called.place(inner) if called and inner else (self, name)

    def text(self, called=False):
        """Its file. `called`: another workflow calls it."""
        out, ids = [f"name: {self.name}", "on:"], {}
        for event in (*self.on, *["workflow_call"] * called):
            about = dict(push=self.branches and f"branches: [{', '.join(self.branches)}]", pull_request=", ".join(
                ["types: [opened, synchronize, reopened, labeled]"] * self.labels + ["paths-ignore: ['docs/**']"] * bool(self.when)))
            out.append(f"  {event}: {{{about.get(event) or ''}}}")
        if self.hears is not None:
            out.append(f"  workflow_run: {{workflows: [{', '.join(self.hears)}], types: [completed]}}")
        out += ["concurrency: {group: one-at-a-time, queue: max}"] * self.alone
        out.append("jobs:")
        here = "$" if called else "."  # GitHub takes either
        for caller, flow in (self.calls or {}).items():
            out += [f"  {caller}:", f"    uses: {here}/.github/workflows/{flow.file}", "    secrets: inherit"]
        own = {}
        for job in self.jobs:
            if self.place(job.name)[0] is self and not job.later:
                one = "land" if job.lit else re.sub(r"\W+", "-", job.name).strip("-").lower()
                while one in own:  # two jobs of one name
                    one += "2"
                own[one] = job
                ids.setdefault(job.name, []).append(one)
        for one, job in own.items():
            needs = [i for name in job.needs for i in ids.get(name, [name.partition(" / ")[0]])]
            out += [f"  {one}:", *(f"    {line}" for line in job.text(list(dict.fromkeys(needs))))]
        return "\n".join(out) + "\n"

    def called(self, caller="flight"):
        """The jobs as another workflow shows them that calls this one, and the job that runs lit."""
        jobs = [replace(j, name=f"{caller} / {j.name}", needs=tuple(f"{caller} / {n}" for n in j.needs)) for j in self.jobs]
        return (*jobs, Job(LAND, needs=tuple(j.name for j in jobs), collects=True, lit=True))


@dataclass
class Ran:
    """One job of a run."""
    id: int
    job: Job
    started: float
    conclusion: str = None
    ended: float = None
    going: bool = True  # False while it waits for its turn
    runner: str = None

    @property
    def result(self):
        """What it comes to for the jobs that need it, and for its run."""
        return "SUCCESS" if self.conclusion == "FAILURE" and self.job.may_fail else self.conclusion


@dataclass
class Run:
    id: int
    workflow: Workflow
    event: str
    sha: str
    branch: str
    tree: str  # what it really tests
    created: float
    plan: list = field(default_factory=list)  # the jobs that its workflow has in that tree
    jobs: list = field(default_factory=list)
    done: bool = False
    cancelled: bool = False

    @property
    def conclusion(self):
        if not self.done:
            return None
        ends = [j.result for j in self.jobs] or ["CANCELLED"] * self.cancelled
        return next((e for e in ("FAILURE", "CANCELLED") if e in ends), "SUCCESS")


@dataclass
class Pull:
    number: int
    branch: str
    head: str
    author: str = "dev"
    labels: set = field(default_factory=set)
    state: str = "OPEN"
    draft: bool = False
    approved: bool = True
    base: str = "main"
    forced: bool = False  # someone replaced what that branch held
    fork: bool = False
    opened: float = 0
    ready: float = 0  # when someone last asked for it to land
    merged: float = None
    merge_commit: str = None
    retargeted: bool = False
    threads: list = field(default_factory=list)
    auto_merge: bool = False
    unknown: int = 0  # reads that still answer mergeStateStatus UNKNOWN
    comments: list = field(default_factory=list)  # their ids
    removed: list = field(default_factory=list)  # queue removals
    history: list = field(default_factory=list)  # of its labels: whether one was put on, its name, and when

    @property
    def batch(self):
        return self.branch.startswith((BATCH, "lit/"))


class World:
    names = ("test",)  # the checks that whatever lands must have passed

    def __init__(self, root, *, workflows=(Workflow(),), lit=None, seed=0, required=("test",), protected=True,
                 classic=False, queue=False, builds=1, app=True, unknown=1, faults=0.0, lost=0.0, moved=0.0, rules=(),
                 strict=False, lag=5):
        self.root, self.random = Path(root), random.Random(seed)
        self.workflows, self.protected, self.app, self.lag = list(workflows), protected, app, lag
        # The workflow lit runs in. GitHub shows the run that a label starts among the checks of its
        # pull request.
        callers = {job.name.partition(" / ")[0] for job in (lit.jobs if lit else ()) if not job.lit}
        skipped = [Job(name, events=("workflow_dispatch",)) for name in sorted(callers)]
        self.home = lit and Workflow(lit.name, lit.file, (*skipped, Job(LAND, lit=True)), on=("pull_request_target",))
        self.hears = lit and lit.hears  # the names of the workflows whose end wakes lit; None is all of them
        if lit:
            self.workflows.append(lit)
        # `classic`: branch protection as it was before rulesets. `rules=None`: a private repository on a
        # plan without either.
        self.classic = classic
        self.required, self.rules, self.strict = tuple(required), rules if rules is None else list(rules), strict
        self.unknown, self.faults, self.lost, self.moved = unknown, faults, lost, moved
        self.queue = [] if queue else None  # the numbers in GitHub's own merge queue
        self.builds = builds  # how many of them it tests at once
        self.groups = {}  # number -> group commit under test
        self.now, self.seq, self.events, self.calls = START, 0, [], []
        self.pulls, self.runs, self.jobs, self.statuses, self.landings = {}, [], [], {}, []
        self.comments, self.problems, self.requests, self.known_labels = [], [], 0, set()
        self.by_others = set()  # the ids of comments that somebody else wrote
        self.wrote = []  # all that comments said at some time
        self.aside = ()  # jobs that say nothing about what lands
        self.sometimes = {}  # a check that only some of what lit pushes must have passed, and what: as `Job.when`
        self.tells = True  # whether lit hears what became of the jobs that its own needs
        self.blocks = set()  # pull requests that a rule lit cannot read keeps from landing
        self.changed = set()  # what a workflow that asks for changed files hears (see `looks`)
        self.lost_runs = set()  # GitHub never gives these a job
        self.gone = set()  # pull requests that GitHub does not show any more
        self.keeps = False  # a rule keeps lit from deleting branches
        self.runners, self.line = None, []  # how many there are, if not enough, and what waits for one
        self.kill_at, self.proc, self.after, self.refused = None, None, None, False
        self.lock = threading.RLock()
        self.trees, self.verdicts, self.merges, self.files, self.green = {}, {}, {}, {}, set()
        self.remote = self.root / "remotes" / (REPO + ".git")
        self.remote.parent.mkdir(parents=True)
        self.git("init", "-q", "--bare", "-b", "main", str(self.remote), cwd=self.root)
        for key, value in (("core.logAllRefUpdates", "always"), ("gc.auto", "0"), ("uploadpack.allowAnySHA1InWant", "true")):
            self.git("config", key, value)
        # A pass killed right after its push reached GitHub, before it saw the reply; branches that
        # take no push; a token that may not push workflow files.
        self.hook("post-receive", 'if [ -f kill-on-push ]; then n=$(cat kill-on-push); if [ "$n" -le 1 ]; then rm kill-on-push; '
                  'kill -9 "$(cat lit.pid)"; else echo $((n - 1)) > kill-on-push; fi; fi\n')
        self.hook("update", 'if [ "$1" = refs/heads/main ] && [ -f refuse-main ]; then cat refuse-main >&2; exit 1; fi\n'
                  'case "$1" in refs/heads/lit/*) if [ -f refuse-lit ]; then cat refuse-lit >&2; exit 1; fi;; esac\n'
                  'if [ -f no-workflows ] && [ "$3" != 0000000000000000000000000000000000000000 ] && '
                  '! git diff --quiet refs/heads/main "$3" -- .github/workflows; then '
                  'echo "refusing to allow a GitHub App to create or update workflow without \\`workflows\\` permission" >&2; exit 1; fi\n')
        flows, called = list(self.workflows), []
        for flow in flows:
            called += (flow.calls or {}).values()
            flows += (w for w in (flow.calls or {}).values() if all(w is not known for known in flows))
        files = {f".github/workflows/{w.file}": w.text(any(w is flow for flow in called)) for w in flows if w.app == ACTIONS}
        self.main = self.commit(None, {"README": "base\n", "shared.txt": "one\ntwo\nthree\n", **files}, "base")
        self.git("update-ref", "refs/heads/main", self.main)
        self.moves = 1  # lines of main's reflog already seen
        world = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do(self):
                raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                with world.lock:
                    code, body = world.reply(self.command, self.path, json.loads(raw) if raw.strip() else None)
                if code is None:
                    self.close_connection = True
                    return
                data = json.dumps(body).encode() if body is not None else b""
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST = do_PATCH = do_PUT = do_DELETE = do

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, kwargs=dict(poll_interval=0.02), daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def hook(self, name, script):
        path = self.remote / "hooks" / name
        path.write_text("#!/bin/sh\n" + script)
        path.chmod(0o755)

    # Git

    def git(self, *args, cwd=None, data=None, check=True):
        proc = subprocess.run(["git", *args], cwd=cwd or self.remote, input=data, capture_output=True,
                              env=dict(os.environ, **IDENTITY, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull))
        if check and proc.returncode:
            raise RuntimeError(f"git {' '.join(args)}: {proc.stderr.decode()}")
        return proc.stdout.decode().strip() if check else proc

    def commit(self, parent, files, message, second=None):
        """A commit of `files` on `parent` (and merging `second`), made without a checkout."""
        out = [f"commit refs/world/scratch\nmark :1\ncommitter Agent <agent@example.com> {int(self.now)} +0000\n"
               f"data {len(message.encode())}\n{message}\n"]
        if parent:
            out.append(f"from {parent}\n")
        if second:
            out.append(f"merge {second}\n")
        for path, text in files.items():
            out.append(f"M 100644 inline {path}\ndata {len(text.encode())}\n{text}\n")
        self.git("update-ref", "-d", "refs/world/scratch", check=False)
        self.git("fast-import", "--quiet", "--force", data="".join(out).encode())
        return self.git("rev-parse", "refs/world/scratch")

    def tree(self, sha):
        if sha not in self.trees:
            self.trees[sha] = self.git("rev-parse", sha + "^{tree}")
        return self.trees[sha]

    def file(self, tree, path):
        """What is in a file, or nothing where it is not there."""
        if (tree, path) not in self.files:
            self.files[tree, path] = self.git("show", f"{tree}:{path}", check=False).stdout.decode()
        return self.files[tree, path]

    def merge(self, ours, theirs):
        """The merged tree, or None when the two conflict."""
        key = (ours, theirs)
        if key not in self.merges:
            done = self.git("merge-tree", "--write-tree", ours, theirs, check=False)
            self.merges[key] = done.stdout.decode().split()[0] if done.returncode == 0 else None
        return self.merges[key]

    def holds(self, sha, ancestor):
        return self.git("merge-base", "--is-ancestor", ancestor, sha, check=False).returncode == 0

    def record(self, lane="active"):
        """lit's own record, or {} when it keeps none."""
        shown = self.git("show", "-s", "--format=%B", f"refs/heads/lit/{lane}/main", check=False)
        return json.loads(shown.stdout) if shown.returncode == 0 else {}

    def refs(self, prefix="refs/heads/lit"):
        rows = self.git("for-each-ref", "--format=%(refname) %(objectname)", prefix).splitlines()
        return dict(r.split() for r in rows)

    def leftovers(self):
        """What lit still keeps, apart from what it remembers for next time."""
        active, train = self.record(), self.record("train")
        # The branch of a batch that went through GitHub's queue is GitHub's to delete.
        batches = {} if self.queue is not None else self.refs("refs/heads/codex")
        found = [r for r in {**self.refs(), **batches} if "/prior-rejections/" not in r]
        if set(active) <= {"remaining", "red"} and not active.get("remaining"):
            found = [r for r in found if r != "refs/heads/lit/active/main"]
        if not set(train) & {"flights", "suspects", "control", "doubt", "broken", "owed", "sweep"}:
            found = [r for r in found if r != "refs/heads/lit/train/main"]
        return found + [f"batch PR #{n}" for n, pr in self.pulls.items() if pr.batch and pr.state == "OPEN"]

    # Time

    def at(self, delay, act, *args):
        self.seq += 1
        heapq.heappush(self.events, (self.now + delay, self.seq, act, args))

    def advance(self, seconds):
        """Let `seconds` pass, with everything that happens in them."""
        until = self.now + seconds
        while self.events and self.events[0][0] <= until:
            self.step()
        self.now = until

    def step(self):
        """Go to the next thing that happens and do it."""
        t, _, act, args = heapq.heappop(self.events)
        self.now = max(self.now, t)
        with self.lock:
            act(*args)

    def wake(self, why, job=None):
        """Something happened that starts a pass of lit: `job`, a run and its job, or one of its own."""
        self.calls.append((self.now, why, job))

    def heard(self, run):
        """Whether the start and the end of this run wake lit (`on: workflow_run`). What a workflow's
        own token starts wakes nobody, and `on: check_run` is not for a commit that Actions ran on."""
        ours = self.home and run.workflow.file == self.home.file
        if run.workflow.app != ACTIONS:
            return run.done and not any(r.sha == run.sha and r.workflow.app == ACTIONS for r in self.runs)
        named = self.hears is None or run.workflow.name in self.hears
        return not ours and named and run.event != "push" and (self.app or run.event != "workflow_dispatch")

    # Actions

    def words(self, tree):
        """What each changes/N in this tree says."""
        out = self.git("grep", "-h", "-e", "", "--full-name", "--heading", tree, "--", "changes/", check=False)
        found, name = {}, None
        for line in out.stdout.decode().splitlines():
            if line.startswith(tree):
                name = line.rpartition("/")[2]
            else:
                found[name] = line.split()
        return found

    def verdict(self, tree):
        """What the code in this tree does when tested, flaky runs aside: SUCCESS, FAILURE or None."""
        if tree not in self.verdicts:
            words, idle = self.words(tree), ["document"]
            said = {w[0] for w in words.values() if len(w) == 1 or words.get(w[1], idle) != idle}
            self.verdicts[tree] = None if "hang" in said else "FAILURE" if said & {"bad", "clash"} else "SUCCESS"
        return self.verdicts[tree]

    def passes(self, sha):
        return self.verdict(self.tree(sha)) == "SUCCESS"

    def looks(self, sha):
        """A filter for changed files compares a commit with where it left the branch, or one that is
        on the branch with the one before."""
        onto = self.git("merge-base", "main", sha, check=False).stdout.decode().strip()
        onto = f"{sha}^" if onto == sha else onto or "main"
        self.changed = set(self.git("diff", "--name-only", onto, sha).splitlines())

    def start(self, event, sha, branch, *, tree=None, workflows=None):
        for workflow in self.workflows if workflows is None else workflows:
            if event not in workflow.on or (event == "push" and workflow.branches and branch not in workflow.branches):
                continue
            tree = tree or self.tree(sha)
            if workflow.when:
                self.looks(sha)
                if not workflow.when(self, tree):
                    continue
            run = Run(1000 + len(self.runs), workflow, event, sha, branch, tree, self.now, self.plan(workflow, tree))
            self.runs.append(run)
            if self.heard(run):
                self.wake("a run started")
            self.at(self.lag, self.spread, run)

    def plan(self, workflow, tree):
        """The jobs that `workflow` has in this tree, going by its files there."""
        def there(job):
            flow, name = workflow.place(job.name)
            return f"name: {json.dumps(name)}\n" in self.file(tree, f".github/workflows/{flow.file}")
        whole = workflow.app != ACTIONS or workflow.on == ("pull_request_target",)
        return [job for job in workflow.jobs if whole or there(job)]

    def spread(self, run):
        """Create the jobs of `run` whose needs are over."""
        if run.done or run.id in self.lost_runs:
            return
        before = [r for r in self.runs if r.workflow is run.workflow and r.id < run.id and not r.done]
        if run.workflow.alone and before and not run.jobs:
            self.at(10, self.spread, run)
            return
        if any(job.when for job in run.plan):
            self.looks(run.sha)
        ends = {j.job.name: j.result for j in run.jobs if j.conclusion}
        names = {job.name for job in run.plan}
        for job in run.plan:
            awaited = names & set(job.needs)
            if any(j.job is job for j in run.jobs) or not awaited <= set(ends):
                continue
            found = Ran(len(self.jobs), job, self.now)
            self.jobs.append(found)
            run.jobs.append(found)
            needs = [ends[n] for n in awaited]
            if job.lit:
                found.going = False
                self.wake("a job of its own", (run, found))
            elif (job.events and run.event not in job.events) or (job.when and not job.when(self, run.tree)):
                self.finish(run, found, job.idle)
            elif job.collects:
                self.at(3, self.finish, run, found, "FAILURE" if set(needs) & {"FAILURE", "CANCELLED"} else "SUCCESS")
            elif any(e != "SUCCESS" for e in needs):
                self.finish(run, found, "SKIPPED")
            else:
                found.going = False
                self.line.append((run, found))
                self.hand()
        if all(j.conclusion for j in run.jobs) and len(run.jobs) == len(run.plan) and not run.done:
            run.done = True
            if self.heard(run):
                self.wake("a run ended")
            for n, group in list(self.groups.items()):
                if group == run.sha:
                    self.settle(n, group)

    def hand(self, runners=None):
        """Give the jobs that wait for a runner one, as far as there are any."""
        self.runners = self.runners if runners is None else runners
        while self.line and (self.runners is None or sum(j.runner == "busy" for j in self.jobs) < self.runners):
            run, ran = self.line.pop(0)
            if ran.conclusion:
                continue  # it was cancelled
            job, ran.going, ran.runner, ran.started = ran.job, True, "busy", self.now
            self.post(run, ran, "PENDING")
            end = "SUCCESS" if job.blind or job.idles else self.verdict(run.tree)
            if end == "SUCCESS" and (self.random.random() < job.flake or job.breaks and job.breaks(self, run.tree)):
                end = "FAILURE"
            seconds = job.seconds * self.random.uniform(0.9, 1.15)
            self.at(seconds if end else 4 * job.seconds, self.finish, run, ran, end or "CANCELLED")

    def finish(self, run, ran, conclusion):
        if ran.conclusion:
            return
        ran.conclusion, ran.ended = conclusion, self.now
        if ran.runner == "busy":
            ran.runner = "done"
            self.hand()
        if conclusion == "SUCCESS" and not ran.job.collects:
            self.green.add((run.tree, ran.job.name.rpartition(" / ")[2]))
        self.post(run, ran, conclusion)
        self.at(1, self.spread, run)

    def post(self, run, ran, state):
        if ran.job.status and state != "SKIPPED":
            state = "ERROR" if state == "CANCELLED" else state
            self.statuses.setdefault(run.sha, {})[ran.job.status] = (state, self.now, run.id)

    def cancel(self, run):
        for ran in run.jobs:
            self.finish(run, ran, "CANCELLED")
        run.done = run.cancelled = True

    def rollup(self, sha):
        """The runs whose jobs a commit's rollup shows. A run that a dispatch started is not among them."""
        return [run for run in self.runs if run.sha == sha and run.event != "workflow_dispatch"]

    def newest(self, sha):
        """The runs that decide about a commit: the newest for each workflow file and event."""
        return list({(run.workflow.file, run.event, run.branch): run for run in self.rollup(sha)}.values())

    def state(self, sha, name):
        """SUCCESS, FAILURE or another conclusion, PENDING, or None when nothing reported."""
        found = [(j.conclusion or "PENDING") for run in self.newest(sha) for j in run.jobs if j.job.name == name]
        if name in self.statuses.get(sha, {}):
            found.append(self.statuses[sha][name][0])
        return next((s for s in found if s not in FINE), found[0]) if found else None

    def fit(self, sha):
        return all(self.state(sha, name) in FINE for name in self.required)

    # Pull requests

    def open(self, word="good", *, ready=True, files=None, onto=None, **extra):
        """Open a pull request that adds changes/N saying `word`, and return its number."""
        n = 1 + max((k for k, pr in self.pulls.items() if not pr.batch), default=0)
        head = self.commit(onto or self.main, {f"changes/{n}": word + "\n", **(files or {})}, f"change {n}")
        branch = extra.pop("branch", f"topic-{n}")
        self.git("update-ref", f"refs/heads/{branch}", head)
        self.git("update-ref", f"refs/pull/{n}/head", head)
        self.pulls[n] = Pull(n, branch, head, opened=self.now, unknown=self.unknown, **extra)
        self.start("push", head, branch)
        self.test(self.pulls[n])
        if ready:
            self.label(n)
        return n

    def label(self, n, name="lit-ready", *, off=False):
        """Someone puts a label on a pull request, or takes it `off`."""
        pr = self.pulls[n]
        if (name in pr.labels) != off:
            return
        self.mark(pr, name, off)
        if not off:
            pr.ready = self.now
            for flow in (w for w in self.workflows if w.labels):
                idle = tuple(replace(job, events=("labeled",)) for job in flow.jobs)
                self.test(pr, [replace(flow, jobs=idle)])
        if self.home:
            self.happens(pr, name)
        else:
            self.wake("a label")

    def happens(self, pr, label=None):
        """Whatever becomes of a pull request starts lit's own workflow. Without lit's label on it the job there
        is skipped, unless that is the one that changed."""
        if self.home:
            idle = tuple(replace(job, lit=False, events=("workflow_dispatch",)) for job in self.home.jobs)
            asked = "lit-ready" in pr.labels | {label}
            self.start("pull_request_target", pr.head, pr.branch, workflows=[
                self.home if asked else replace(self.home, jobs=idle)])

    def mark(self, pr, name, off=False):
        """Changes a label and notes when. What a workflow's own token does wakes nobody."""
        if (name in pr.labels) == off:
            (pr.labels.discard if off else pr.labels.add)(name)
            pr.history.append((not off, name, self.now))

    def drafted(self, n, draft=True):
        """The author turns a pull request into a `draft`, or back. CI does not run for that."""
        self.pulls[n].draft = draft
        self.happens(self.pulls[n])

    def finished(self, n):
        """The author says that a draft is done."""
        self.drafted(n, False)

    def drop(self, n, again=None):
        """Someone closes a pull request, and after `again` seconds opens it once more, which only CI hears."""
        pr = self.pulls[n]
        pr.state = "CLOSED"
        self.happens(pr)
        if again:
            self.at(again, self.reopen, pr)

    def reopen(self, pr):
        pr.state, pr.unknown = "OPEN", self.unknown
        self.test(pr)

    def test(self, pr, workflows=None):
        """GitHub tests the merge of a pull request into its base, and nothing while it conflicts."""
        tree = self.merge(self.main if pr.base == "main" else f"refs/heads/{pr.base}", pr.head)
        if tree:
            self.start("pull_request", pr.head, pr.branch, tree=tree, workflows=workflows)

    def push(self, n, word="good", *, update=False, files=None):
        """The author pushes again: a new change file, on top of the branch when `update`, which also
        settles any clash with what landed there."""
        pr = self.pulls[n]
        clashes = [m for m, w in self.words(self.tree(self.main)).items() if w[1:] == [str(n)]] if update else []
        merged = {f"changes/{m}": "good\n" for m in clashes} | {f"changes/{n}": word + "\n", **(files or {})}
        head = self.commit(pr.head, merged, f"change {n} again")
        if update and not self.holds(head, self.main):
            tree = self.merge(self.main, head)
            if tree is None:  # the author resolves the conflict in favour of the branch
                head = self.commit(self.main, merged, f"change {n} redone", second=head)
            else:
                head = self.git("commit-tree", tree, "-p", head, "-p", self.main, "-m", "update")
        self.move_head(pr, head)
        return head

    def move_head(self, pr, head):
        self.git("update-ref", f"refs/heads/{pr.branch}", head)
        self.git("update-ref", f"refs/pull/{pr.number}/head", head)
        pr.head, pr.unknown = head, self.unknown
        self.start("push", head, pr.branch)
        self.test(pr)
        self.happens(pr)

    def push_main(self, files=None, to=None):
        """Someone else pushes to the branch, or replaces what it holds."""
        head = to or self.commit(self.main, files, "pushed by hand")
        for pr in self.pulls.values():
            pr.forced |= not self.holds(head, self.main)
        self.git("update-ref", "refs/heads/main", head)
        self.sync(ours=False)
        self.start("push", head, "main")
        self.wake("a push")

    @property
    def frozen(self):
        """The rule "Restrict updates": nobody may change the branch who is not on its list."""
        return "update" in (self.rules or ())

    def merge_state(self, pr):
        if pr.unknown > 0:
            pr.unknown -= 1
            return "UNKNOWN"
        if self.merge(self.main, pr.head) is None:
            return "DIRTY"
        if self.strict and not self.holds(pr.head, self.main):
            return "BEHIND"  # whatever else is missing
        ready = pr.approved and not pr.draft and (self.fit(pr.head) or not self.protected)
        if not ready or pr.number in self.blocks or self.frozen:
            return "BLOCKED"
        ends = [j.conclusion for run in self.newest(pr.head) for j in run.jobs]
        ends += [s for s, _, _ in self.statuses.get(pr.head, {}).values()]
        return "CLEAN" if all(e in FINE for e in ends) else "UNSTABLE"

    def sync(self, ours=True):
        """Read what was pushed since the last look and hold lit to its promises."""
        rows = self.git("reflog", "show", "--format=%H", "refs/heads/main").splitlines()[::-1]
        for new in rows[self.moves:]:
            old, self.main = self.main, new
            fresh = set(self.git("rev-list", new, "^" + old).splitlines())
            by_merge = [pr for pr in self.pulls.values() if pr.merge_commit == new]
            landed = by_merge or [pr for pr in self.pulls.values() if pr.state == "OPEN" and pr.head in fresh]
            if ours:
                closed = [pr.number for pr in self.pulls.values() if pr.state == "CLOSED" and not pr.batch and pr.head in fresh]
                self.problems += [f"#{n} landed, but someone closed it" for n in closed]
                if not self.holds(new, old):
                    self.problems.append(f"main went from {old[:8]} to {new[:8]}, which does not hold it")
                if not by_merge:
                    self.prove(old)
                for pr in landed:
                    if pr.batch:
                        continue
                    own = [n for n in self.required if self.state(pr.head, n) not in FINE]
                    said = pr.approved and not pr.draft and not pr.threads and pr.number not in self.blocks
                    if own or "lit-ready" not in pr.labels or not said:
                        self.problems.append(f"#{pr.number} landed without being ready ({own or 'label or review'})")
                    if self.git("rev-parse", f"refs/heads/{pr.branch}") != pr.head:
                        self.problems.append(f"#{pr.number} landed at an older head")
                if self.app:
                    self.start("push", new, "main")
            for pr in landed:
                pr.state, pr.merged = "MERGED", self.now
            for pr in self.pulls.values():
                pr.unknown = self.unknown
            self.landings.append(dict(at=self.now, old=old, new=new, ours=ours,
                                      pulls=[pr.number for pr in landed if not pr.batch]))
        self.moves = len(rows)
        self.elsewhere()

    def elsewhere(self):
        """Another CI than Actions builds every branch that is pushed, those of batches too."""
        flows = [w for w in self.workflows if w.app != ACTIONS and w.branches is None]
        for ref, sha in self.refs("refs/heads/lit/flight").items() if flows else ():
            if not any(r.sha == sha and r.workflow in flows for r in self.runs):
                self.start("push", sha, ref.removeprefix("refs/heads/"), workflows=flows)

    def proven(self, more=()):
        """Whether what the branch holds passed every named check, and `more`, as that tree."""
        names = *self.names, *more
        return self.passes(self.main) and all((self.tree(self.main), name) in self.green for name in names)

    def prove(self, old):
        tree, newest = self.tree(self.main), {}
        self.changed = set(self.git("diff", "--name-only", old, self.main).splitlines())
        more = [name for name, when in self.sometimes.items() if when(self, tree)]
        if not self.proven(more):
            self.problems.append(f"main moved to {self.main[:8]}, whose tree never passed {[*self.names, *more]}")
        for run in self.runs:
            if run.tree == tree:
                newest[run.workflow.file, run.event] = run
        failed = [j.job.name for run in newest.values() for j in run.jobs if j.result == "FAILURE"
                  and not j.job.lit and j.job.name.split(" / ")[-1] not in self.aside]
        if failed:
            self.problems.append(f"main moved to {self.main[:8]}, whose tree failed {failed}")

    # GitHub's own merge queue: the first entries, each tested on top of the ones ahead of it

    def testing(self, group):
        return [r for r in self.runs if r.sha == group and r.event == "merge_group" and not r.done]

    def settle(self, n, group):
        if self.groups.get(n) != group or self.testing(group):
            return
        if not self.fit(group):
            self.unqueue(n, "failed_checks")
        while self.queue and (first := self.groups.get(self.queue[0])) and not self.testing(first) and self.fit(first):
            n = self.queue.pop(0)
            self.git("update-ref", "refs/heads/main", self.groups.pop(n))
            self.pulls[n].merged = self.now
            self.sync()
        self.build_groups()

    def unqueue(self, n, why):
        """Takes an entry out. Those behind it were tested on top of it, so they start again."""
        for other in self.queue[self.queue.index(n):]:
            for run in self.testing(self.groups.pop(other, None)):
                self.cancel(run)
        self.queue.remove(n)
        self.pulls[n].removed.append(why)

    def build_groups(self):
        base = self.main
        for n in self.queue[:self.builds]:
            if n not in self.groups:
                tip = self.pulls[n].head
                tree = self.merge(base, tip)
                if tree is None:
                    self.unqueue(n, "merge_conflict")
                    return self.build_groups()
                group = self.git("commit-tree", tree, "-p", base, "-p", tip, "-m", f"Merge #{n}")
                self.groups[n] = group
                self.start("merge_group", group, f"gh-readonly-queue/main/pr-{n}-{base}")
            base = self.groups[n]

    # What lit reads

    def check_run(self, run, ran):
        going = "IN_PROGRESS" if ran.going else "QUEUED"
        return dict(
            __typename="CheckRun", name=ran.job.name, status="COMPLETED" if ran.conclusion else going,
            conclusion=ran.conclusion, startedAt=iso(ran.started),  # also while it waits for a runner
            completedAt=ran.ended and iso(ran.ended),
            detailsUrl=f"{PAGE}/actions/runs/{run.id}/job/{ran.id}" if run.workflow.app == ACTIONS else "https://example.com/1",
            isRequired=lambda pullRequestNumber: ran.job.name in self.required,
            checkSuite=lambda: self.suite(run))

    def suite(self, run):
        page, app = f"/{REPO}/actions/workflows/{run.workflow.file}", run.workflow.app
        return dict(
            __typename="CheckSuite", id=f"suite{run.id}",
            status="COMPLETED" if run.done else "IN_PROGRESS" if run.jobs else "QUEUED",
            conclusion=run.conclusion, branch=dict(name=run.branch),
            app=dict(slug="github-actions" if app == ACTIONS else f"app-{app}", databaseId=app),
            workflowRun=dict(databaseId=run.id, event=run.event, url=f"{PAGE}/actions/runs/{run.id}",
                             workflow=dict(name=run.workflow.name, resourcePath=page)) if app == ACTIONS else None,
            checkRuns=lambda first, filterBy=None, after=None: dict(
                pageInfo=WHOLE, nodes=[self.check_run(run, j) for j in run.jobs]))

    def commit_node(self, sha):
        shown = [r for r in self.rollup(sha) if r.jobs]
        checks = [self.check_run(run, ran) for run in shown for ran in run.jobs]
        posted = [dict(__typename="StatusContext", context=name, state=state, createdAt=iso(at),
                       creator=dict(login="github-actions"), targetUrl=f"{PAGE}/actions/runs/{run}",
                       isRequired=lambda pullRequestNumber, name=name: name in self.required)
                  for name, (state, at, run) in self.statuses.get(sha, {}).items()]
        both = checks + posted
        suites = [self.suite(r) for r in self.runs if r.sha == sha and r.workflow.app == ACTIONS]
        return dict(__typename="Commit", oid=sha, status=dict(contexts=posted) if posted else None,
                    associatedPullRequests=lambda first: dict(nodes=[
                        dict(number=p.number, state=p.state, headRefOid=p.head)
                        for p in self.pulls.values() if p.head == sha and p.state != "CLOSED"]),
                    checkSuites=lambda last, filterBy: dict(nodes=suites[-last:]),
                    statusCheckRollup=dict(state="PENDING", contexts=lambda first, after=None: dict(
                        totalCount=len(both), pageInfo=WHOLE, nodes=both)) if both else None)

    def pull_node(self, number):
        pr = self.pulls.get(number)
        if pr is None or number in self.gone:
            return None
        queued = self.queue is not None and number in self.queue
        group = self.groups.get(number)

        def timeline(itemTypes, last=None, first=None, after=None):
            nodes = []
            if "REMOVED_FROM_MERGE_QUEUE_EVENT" in itemTypes:
                nodes += [dict(__typename="RemovedFromMergeQueueEvent", id=f"removed-{number}-{i}", reason=why,
                               createdAt=iso(self.now)) for i, why in enumerate(pr.removed)]
            if "LABELED_EVENT" in itemTypes:
                nodes += [dict(__typename="LabeledEvent" if on else "UnlabeledEvent", createdAt=iso(at), label=dict(name=name))
                          for on, name, at in pr.history]
            if "BASE_REF_CHANGED_EVENT" in itemTypes and pr.retargeted:
                nodes.append(dict(__typename="BaseRefChangedEvent"))
            if "BASE_REF_FORCE_PUSHED_EVENT" in itemTypes and pr.forced:
                nodes.append(dict(__typename="BaseRefForcePushedEvent"))
            return dict(nodes=nodes[-last:] if last else nodes[:first], pageInfo=WHOLE)

        def comments(last):
            return dict(nodes=[dict(databaseId=i, body=self.comments[i - 1], viewerDidAuthor=i not in self.by_others)
                               for i in pr.comments][-last:])
        head = None if pr.batch and not self.git("for-each-ref", f"refs/heads/{pr.branch}") else pr.head
        owner = "stranger/repo" if pr.fork else REPO
        return dict(
            __typename="PullRequest", id=f"pr{number}", number=number, state=pr.state, isDraft=pr.draft,
            isCrossRepository=pr.fork, headRefOid=pr.head, headRefName=pr.branch, baseRefName=pr.base,
            headRef=dict(target=dict(oid=head)) if head else None, updatedAt=iso(self.now),
            mergeStateStatus=lambda: self.merge_state(pr), reviewDecision="APPROVED" if pr.approved else "REVIEW_REQUIRED",
            isInMergeQueue=queued, mergeQueueEntry=dict(
                position=self.queue.index(number) + 1, state="AWAITING_CHECKS",
                headCommit=self.commit_node(group) if group else None) if queued else None,
            author=dict(login=pr.author), headRepository=dict(nameWithOwner=owner), url=f"{PAGE}/pull/{number}",
            mergeCommit=pr.merge_commit and dict(oid=pr.merge_commit), mergedAt=pr.merged and iso(pr.merged),
            autoMergeRequest=dict(enabledAt=iso(self.now)) if pr.auto_merge else None,
            labels=lambda first: dict(nodes=[dict(name=name) for name in sorted(pr.labels)]),
            reviewThreads=lambda first, after=None: dict(nodes=[dict(isResolved=False) for _ in pr.threads], pageInfo=WHOLE),
            commits=lambda last: dict(nodes=[dict(commit=self.commit_node(pr.head))]), timelineItems=timeline,
            comments=comments)

    def repository(self, owner, name):
        def ref(qualifiedName):
            oid = self.refs(qualifiedName).get(qualifiedName)
            return dict(target=dict(oid=oid)) if oid else None

        def pulls(headRefName, baseRefName=None, states=(), first=None):
            return dict(nodes=[self.pull_node(n) for n, pr in self.pulls.items() if pr.branch == headRefName])

        def queue(branch):
            if self.queue is None:
                return None
            tail = self.queue[-1:]
            return dict(id="queue", entries=lambda last: dict(nodes=[dict(
                pullRequest=dict(number=n, headRefOid=self.pulls[n].head),
                headCommit=dict(oid=self.groups[n]) if n in self.groups else None) for n in tail]))

        def commit(oid=None, expression=None):
            known = self.git("cat-file", "-t", oid, check=False)
            return self.commit_node(oid) if known.returncode == 0 else None
        return dict(id="repo-id", pullRequest=self.pull_node, ref=ref, pullRequests=pulls, mergeQueue=queue, object=commit)

    # What lit asks for

    def mutation(self):
        def create(input):
            branch = input["headRefName"]
            head = self.refs(f"refs/heads/{branch}")[f"refs/heads/{branch}"]
            if any(pr.branch == branch and pr.state == "OPEN" for pr in self.pulls.values()):
                raise PermissionError(f"A pull request already exists for owner:{branch}.")
            n = 1 + max([*self.pulls, 9000])  # batches are numbered apart, so that tests can name the rest
            self.pulls[n] = Pull(n, branch, head, "lit", opened=self.now, draft=input["draft"], unknown=self.unknown)
            if self.app:
                self.test(self.pulls[n])
            return dict(pullRequest=dict(url=f"{PAGE}/pull/{n}", number=n))

        def enqueue(input):
            n = int(input["pullRequestId"][2:])
            if self.pulls[n].head != input["expectedHeadOid"]:
                raise PermissionError("Head sha didn't match expected head")
            if n not in self.queue:
                self.queue.append(n)
                self.build_groups()
            return dict(mergeQueueEntry=dict(position=1))

        def change(field, value):
            def act(input):
                setattr(self.pulls[int(input["pullRequestId"][2:])], field, value)
                return dict(clientMutationId=None)
            return act
        return dict(createPullRequest=create, enqueuePullRequest=enqueue,
                    markPullRequestReadyForReview=change("draft", False),
                    disablePullRequestAutoMerge=change("auto_merge", False))

    def reply(self, method, raw, body):
        self.requests += 1
        if self.kill_at is not None:
            self.kill_at -= 1
            if self.kill_at <= 0:
                self.kill_at = None
                self.proc.kill()
                return None, None
        self.sync()
        query = (body or {}).get("query", "").lstrip() if raw == "/graphql" else ""
        writes = method != "GET" and not (raw == "/graphql" and not query.startswith("mutation"))
        if self.faults and self.random.random() < self.faults:
            return 502, dict(message="Bad Gateway")
        try:
            if raw == "/graphql":
                asked = Query(query)
                root = self.mutation() if asked.kind == "mutation" else dict(repository=self.repository)
                try:
                    data = asked.answer(root, body["variables"])
                    named = [(alias, args) for _, name, _, sub in asked.root if name == "repository"
                             for alias, kind, args, _ in sub if kind == "pullRequest" and not data["repository"][alias]]
                    answer = 200, dict(data=data, **dict(errors=[dict(
                        type="NOT_FOUND", path=["repository", alias],
                        message=f"Could not resolve to a PullRequest with the number of {args['number']}.")
                        for alias, args in named]) if named else {})
                except PermissionError as e:
                    answer = 200, dict(data=None, errors=[dict(message=str(e))])
            else:
                answer = self.rest(method, urlsplit(raw), body)
        except Exception as e:  # the fake cannot answer: say so in the test, not only in lit's log
            self.problems.append(f"{method} {raw}: {type(e).__name__} {e}")
            return 500, dict(message=str(e))
        if answer is None:
            self.problems.append(f"{method} {raw} is not served here")
            return 404, dict(message="Not Found")
        if self.after:
            self.after(method, raw, query)  # something else happens right after this answer
        if writes and self.lost and self.random.random() < self.lost:
            return None, None  # it happened, but nobody hears of it
        return answer

    def rest(self, method, url, body):
        path = unquote(url.path).removeprefix(f"/repos/{REPO}/")
        asked = {k: v[0] for k, v in parse_qs(url.query).items()}
        parts = path.split("/")
        if method == "GET" and path == "issues":
            rows = [dict(number=n, pull_request={}) for n, pr in sorted(self.pulls.items())
                    if pr.state == "OPEN" and asked["labels"] in pr.labels and n not in self.gone]
            return 200, rows if asked["page"] == "1" else []
        if parts[0] == "issues":
            return self.issue(method, parts[1:], body)
        if method == "POST" and path == "pulls":
            try:
                made = self.mutation()["createPullRequest"](dict(headRefName=body["head"], draft=body["draft"]))
            except PermissionError as e:
                return 422, dict(message="Validation Failed", errors=[dict(message=str(e))])
            return 201, dict(number=made["pullRequest"]["number"], html_url=made["pullRequest"]["url"])
        if parts[0] == "pulls":
            return self.pull(method, self.pulls[int(parts[1])], parts[2:], body)
        if parts[0] == "actions":
            return self.actions(method, parts[1:], asked, body)
        if method == "DELETE" and path.startswith("git/refs/heads/"):
            ref = path.removeprefix("git/")
            if ref not in self.refs(ref):
                return 422, dict(message="Reference does not exist")
            if self.keeps:
                return 422, dict(message="Repository rule violations found\n\nCannot delete this ref.")
            self.git("update-ref", "-d", ref)
            for pr in self.pulls.values():
                if f"refs/heads/{pr.branch}" == ref and pr.state == "OPEN":
                    pr.state = "CLOSED"
            return 204, None
        if self.rules is None and path in ("rules/branches/main", "branches/main/protection"):
            return 403, dict(message="Upgrade to GitHub Pro or make this repository public to enable this feature.")
        if path == "rules/branches/main":
            apps = {job.name: flow.app for flow in self.workflows for job in flow.jobs}
            checks = [dict(context=n, integration_id=apps.get(n, ACTIONS)) for n in self.required]
            rule = dict(type="required_status_checks", parameters=dict(
                strict_required_status_checks_policy=self.strict, required_status_checks=checks))
            return 200, [rule] * (self.protected and not self.classic) + [dict(type=r) for r in self.rules]
        if path == "branches/main":
            checks = [dict(context=n, app_id=ACTIONS) for n in self.required if self.classic]
            level = "non_admins" if checks else "off"
            return 200, dict(name="main", protected=self.protected, protection=dict(
                enabled=self.classic, required_status_checks=dict(
                    enforcement_level=level, contexts=[c["context"] for c in checks], checks=checks)))
        if parts[0] == "labels":
            if method == "POST":
                self.known_labels.add(body["name"])
                return 201, body
            known = parts[1] in self.known_labels or any(parts[1] in pr.labels for pr in self.pulls.values())
            return (200, dict(name=parts[1])) if known else (404, dict(message="Not Found"))
        return None

    def issue(self, method, parts, body):
        if parts[0] == "comments" and method == "PATCH":
            if any(int(parts[1]) in self.pulls[n].comments for n in self.gone):
                return 404, dict(message="Not Found")
            self.comments[int(parts[1]) - 1] = body["body"]
            self.wrote.append(body["body"])
            return 200, dict(id=int(parts[1]))
        pr = self.pulls[int(parts[0])]
        if pr.number in self.gone:
            return 404, dict(message="Not Found")
        if parts[1] == "comments":
            self.comments.append(body["body"])
            self.wrote.append(body["body"])
            pr.comments.append(len(self.comments))
            return 201, dict(id=len(self.comments))
        if method == "POST":
            for name in body["labels"]:
                self.mark(pr, name)
            return 200, []
        if parts[2] not in pr.labels:
            return 404, dict(message="Label does not exist")
        self.mark(pr, parts[2], off=True)
        return 200, []

    def pull(self, method, pr, parts, body):
        if not parts:
            if method == "PATCH" and pr.state != "MERGED":
                opens = pr.state != "OPEN" and body["state"] == "open"
                pr.state = body["state"].upper().replace("CLOSED", "CLOSED")
                if opens and self.app:
                    self.test(pr)
            known, pr.unknown = pr.unknown <= 0, max(pr.unknown - (method == "GET"), 0)
            return 200, dict(mergeable=self.merge(self.main, pr.head) is not None if known and pr.state == "OPEN" else None, node_id=f"pr{pr.number}", number=pr.number, state="open" if pr.state == "OPEN" else "closed",
                             merged=pr.state == "MERGED", merge_commit_sha=pr.merge_commit)
        if parts == ["update-branch"]:
            if pr.head != body["expected_head_sha"]:
                return 422, dict(message="expected head sha didn't match current head ref.")
            tree = self.merge(self.main, pr.head)
            if tree is None:
                return 422, dict(message="merge conflict between base and head")
            self.move_head(pr, self.git("commit-tree", tree, "-p", pr.head, "-p", self.main, "-m", "Merge branch 'main'"))
            return 202, {}
        assert parts == ["merge"] and method == "PUT", parts
        if pr.head != body["sha"]:
            return 409, dict(message="Head branch was modified. Review and try the merge again.")
        if self.moved and self.random.random() < self.moved:
            return 405, dict(message="Base branch was modified. Review and try the merge again.")
        if pr.unknown > 0:  # GitHub is still working out whether it can be merged
            pr.unknown, self.unsure = pr.unknown - 1, True
            return 405, dict(message="Pull Request is not mergeable")
        if self.frozen:
            return 405, dict(message="Repository rule violations found\n\nCannot update this protected ref.\n\n")
        flows = self.git("diff", "--name-only", f"main...{pr.head}", "--", ".github/workflows")
        if flows and (self.remote / "no-workflows").exists():
            self.refused = True
            return 403, dict(message=f"refusing to allow a GitHub App to create or update workflow `{flows}` without "
                                     "`workflows` permission")
        state = self.merge_state(pr)
        if pr.state != "OPEN" or state in ("DIRTY", "BLOCKED", "BEHIND") or "merge_queue" in (self.rules or ()):
            self.refused = True
            return 405, dict(message=f"Pull Request is not mergeable ({state})")
        parents = ["-p", self.main] + (["-p", pr.head] if body["merge_method"] == "merge" else [])
        pr.merge_commit = self.git("commit-tree", self.merge(self.main, pr.head), *parents, "-m", f"#{pr.number}")
        self.git("update-ref", "refs/heads/main", pr.merge_commit)
        self.unsure = False
        self.sync()
        return 200, dict(sha=pr.merge_commit, merged=True)

    def actions(self, method, parts, asked, body):
        if parts[-1] == "dispatches":
            sha = self.refs(f"refs/heads/{body['ref']}").get(f"refs/heads/{body['ref']}")
            chosen = [w for w in self.workflows if w.file == parts[1]]
            if not chosen:
                return 404, dict(message="Not Found")
            if sha is None:
                return 422, dict(message=f"No ref found for: {body['ref']}")
            if "workflow_dispatch" not in chosen[0].on:
                return 422, dict(message="Workflow does not have 'workflow_dispatch' trigger")
            self.start("workflow_dispatch", sha, body["ref"], workflows=chosen)
            return 204, None
        if parts == ["runs"]:
            found = [r for r in self.runs if r.sha == asked.get("head_sha", r.sha) and r.event == asked.get("event", r.event)]
            return 200, dict(total_count=len(found), workflow_runs=[dict(
                id=r.id, head_sha=r.sha, head_branch=r.branch, event=r.event, run_attempt=1, created_at=iso(r.created),
                status="completed" if r.done else "in_progress", conclusion=(r.conclusion or "").lower() or None) for r in found])
        if parts == ["runs", "1", "jobs"]:  # a pass that something else started
            return 200, dict(jobs=[dict(name=LAND, runner_name="runner", status="in_progress", conclusion=None)])
        run = self.runs[int(parts[1]) - 1000]
        if len(parts) == 2:
            return 200, dict(id=run.id, head_sha=run.sha, status="completed" if run.done else "in_progress")
        if parts[2] == "artifacts":
            return 200, dict(total_count=0, artifacts=[])
        if parts[2] == "jobs":
            return 200, dict(jobs=[dict(name=j.job.name, runner_name=j.runner, conclusion=(j.conclusion or "").lower() or None,
                                        status="completed" if j.conclusion else "in_progress" if j.going else "queued",
                                        started_at=iso(j.started), completed_at=iso(j.ended) if j.ended else None)
                                   for j in run.jobs])
        if parts[2] == "cancel":
            if run.done:
                return 409, dict(message="Cannot cancel a workflow run that is completed.")
            self.cancel(run)
            return 202, {}
        if parts[2] == "rerun-failed-jobs":
            if not run.done or run.conclusion == "SUCCESS":
                return 403, dict(message="This workflow run cannot be retried")
            again = Run(1000 + len(self.runs), run.workflow, run.event, run.sha, run.branch, run.tree, self.now, run.plan)
            self.runs.append(again)
            self.at(self.lag, self.spread, again)
            return 201, {}
        return None

    # lit

    def env(self):
        api = f"http://127.0.0.1:{self.server.server_port}"
        remotes = (self.root / "remotes").as_uri()
        return dict(GITHUB_API_URL=api, GITHUB_GRAPHQL_URL=api + "/graphql", GH_TOKEN="world", NO_PROXY="127.0.0.1",
                    no_proxy="127.0.0.1", GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0=f"url.{remotes}/.insteadOf",
                    GIT_CONFIG_VALUE_0="https://github.com/", GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
                    SOURCE_DATE_EPOCH=str(int(self.now)), HOME=str(self.root), **IDENTITY)

    def results(self, run):
        """What `join(needs.*.result, ' ')` comes to in lit's own job. A job that calls a workflow is what
        that comes to."""
        parts = {}
        for ran in run.jobs:
            parts.setdefault(ran.job.name.partition(" / ")[0], []).append(ran.result)
        ends = [next((e for e in ("FAILURE", "CANCELLED") if e in results), "SUCCESS")
                for caller, results in parts.items() if caller in (run.workflow.calls or {})]
        return " ".join(ends).lower()

    def lit(self, *args, kill_at=None, kill_push=None, inside=None, twin=False, by_hand=False):
        """One `lit intake` at the world's time. `inside`: the run and job of a workflow it runs in.
        `kill_at` kills it at its k-th request, `kill_push` right after its k-th push reached the remote.
        `twin`: another one runs at the same time. `by_hand`: it runs outside any workflow."""
        self.kill_at, self.refused, self.unsure = kill_at, False, False
        env = {k: v for k, v in os.environ.items() if not k.startswith(("GITHUB_", "RUNNER_"))}
        if self.home and not by_hand:
            env.update(GITHUB_RUN_ID="1", GITHUB_WORKFLOW=self.home.name, GITHUB_JOB="land", RUNNER_NAME="runner",
                       GITHUB_WORKFLOW_REF=f"{REPO}/.github/workflows/{self.home.file}@refs/heads/{inside[0].branch if inside else 'main'}")
        if inside:
            run, ran = inside
            ran.going, ran.started, ran.runner = True, self.now, f"runner {ran.id}"
            env.update(GITHUB_RUN_ID=str(run.id), RUNNER_NAME=ran.runner, LIT_NEEDS=self.results(run) if self.tells else "")
        # This entry point pins lit's clock to SOURCE_DATE_EPOCH and turns its pauses into no-ops.
        command = [os.environ["LIT_BIN"], "--internal-parity-rust", "intake", REPO, *args]
        before = self.main

        def start(later=0):
            clock = dict(SOURCE_DATE_EPOCH=str(int(self.now) + later))
            return subprocess.Popen(command, cwd=self.root, env={**env, **self.env(), **clock},
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        other = start(later=1) if twin else None
        self.proc = start()
        (self.remote / "lit.pid").write_text(str(self.proc.pid))
        if kill_push:
            (self.remote / "kill-on-push").write_text(str(kill_push))
        out, _ = self.proc.communicate(timeout=120)
        if other:
            out += "--- and at the same time\n" + other.communicate(timeout=120)[0]
        self.kill_at = None
        (self.remote / "kill-on-push").unlink(missing_ok=True)
        with self.lock:
            self.sync()
            whole = self.proc.returncode >= 0 and not self.refused and not self.unsure
            if self.main != before and any(pr.merge_commit == self.main for pr in self.pulls.values()) and whole:
                self.prove(before)  # merges one by one end where the test was
            if inside:
                self.finish(*inside, "SUCCESS" if self.proc.returncode == 0 else "FAILURE")
        return self.proc.returncode, out
