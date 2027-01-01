"""Exercise the protected queue against two private remotes and recorded GitHub observations."""
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest.mock import patch

from concurrent_merge.engine import Engine, Repo
from concurrent_merge.inputs import verified_changes
from e2e_github import FakeGitHub, git, lit

REPO = "owner/repo"
CONTEXT = "trusted"
WHEN = "2023-11-14T22:13:00Z"
EPOCH = "1700000000"


@unittest.skipUnless(os.environ.get("LIT_BIN"), "compares native intake against Python")
class IntakeCLI(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.remote = self.root / "intake-remote.git"
        work = self.root / "work"
        work.mkdir()
        git(work, "init", "-q", "-b", "main")
        (work / "README").write_text("base")
        git(work, "add", ".")
        git(work, "commit", "-qm", "base")
        self.base = git(work, "rev-parse", "HEAD")
        git(self.root, "init", "--bare", "-q", "-b", "main", str(self.remote))
        git(work, "push", str(self.remote), "main")
        self.prs = {}
        self.members = []
        for n in (1, 2):
            git(work, "checkout", "-q", "-B", f"pr-{n}", self.base)
            (work / f"feature-{n}").write_text(str(n))
            git(work, "add", ".")
            git(work, "commit", "-qm", f"topic {n}")
            head = git(work, "rev-parse", "HEAD")
            git(work, "push", str(self.remote), f"HEAD:refs/pull/{n}/head")
            self.members.append([n, head])
            self.prs[n] = self.pr(n, head)
        repo = Repo(self.remote)
        snapshot = dict(base=self.base, changes=[dict(number=n, head=h, author="dev") for n, h in self.members])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            self.tip, _ = Engine(repo, self.root / "model").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
        self.prs[77] = self.pr(77, self.tip)
        self.branch = f"codex/ci/lit-v1/{self.base}/{self.tip}"
        self.rules = []

    def pr(self, n, head):
        status = dict(context=CONTEXT, state="SUCCESS", createdAt=WHEN, creator=dict(login="github-actions"),
                      targetUrl=f"https://github.com/{REPO}/actions/runs/123")
        return dict(number=n, id=f"pr{n}", state="OPEN", isDraft=False, isCrossRepository=False,
                    headRefOid=head, headRefName=f"pr-{n}", baseRefName="main", mergeStateStatus="CLEAN",
                    reviewDecision=None, isInMergeQueue=False, autoMergeRequest=None, mergeQueueEntry=None,
                    author=dict(login="dev"), headRepository=dict(nameWithOwner=REPO),
                    reviewThreads=dict(nodes=[], pageInfo=dict(hasNextPage=False, endCursor=None)),
                    commits=dict(nodes=[dict(commit=dict(oid=head, status=dict(contexts=[status])))]))

    def get(self, path, reply):
        self.rules.append(dict(method="GET", path=f"/repos/{REPO}/{path}", reply=reply))

    def gql(self, query, data, variables=None):
        row = dict(method="POST", path="/graphql", query_contains=query, reply=dict(data=data))
        if variables is not None:
            row["variables"] = variables
        self.rules.append(row)

    def pulls(self, numbers):
        data = {}
        for n in numbers:
            pr = self.prs[n]
            data[f"p{n}"] = pr
            data[f"r{n}"] = dict(target=dict(oid=pr["headRefOid"]))
        self.gql(f"p{numbers[0]}:pullRequest", dict(repository=data))

    def parity(self, *args, notes=False, expected_exit=0):
        """Run both implementations over the fixture. Landing comments are opt-in (`notes`), so
        the other tests need no reply for them. A commit has no checks unless a test says so."""
        silent = dict(method="POST", path="/graphql", query_contains="query AirGuard",
                      reply=dict(data=dict(repository=dict(object=dict(statusCheckRollup=None)))))
        (self.root / "intake-api.json").write_text(json.dumps([*self.rules, silent]))
        run = lit(self.root, {"LIT_GITHUB_API": "graphql"}, "parity", "--keep", "intake", REPO,
                  "--context", CONTEXT, "--repo-dir", "cache.git", *(["--flight-notes"] if notes else []), *args)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn(f"matches between Python and Rust (exit {expected_exit})", run.stdout)
        path = Path(run.stdout.split("both runs are in ")[1].splitlines()[0])
        self.addCleanup(shutil.rmtree, path, True)
        self.assertFalse((self.root / "cache.git").exists())
        return path / "rust"

    def labels(self, *numbers, label="lit-ready"):
        self.get(f"issues?state=open&labels={label}&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n in numbers])

    def board_pair(self, named=False):
        if not named:
            self.labels(1, 2)
        self.full_suite(1, state="PENDING")
        self.pulls([1, 2])
        self.pulls([77])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False, url="fixture")
        ]))))
        prior = self.rules[-1]
        prior["replies"] = [dict(data=dict(repository=dict(pullRequests=dict(nodes=[])))), prior.pop("reply")]
        self.gql("repository(owner:$o,name:$n){id}", dict(repository=dict(id="repo-id")))
        body = ("lit collected the following ready source revisions before native queue admission. "
                "The protected merge-group workflow validates the combined change.\n\n"
                + "".join(f"- #{n} at `{head}`\n" for n, head in self.members))
        self.gql("draft:$draft", dict(createPullRequest=dict(pullRequest=dict(url="fixture"))),
                 dict(repo="repo-id", base="main", head=self.branch, title="lit batch for #1, #2",
                      body=body, draft=False))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest=dict(mergeQueueEntry=dict(position=1))),
                 dict(pr="pr77", head=self.tip))
        args = ("drain", "--no-wait") if named else ("tick",)
        return self.parity("--max-batch", "auto", "--direct-context", "full", *args)

    def test_tick_pins_both_prs_and_enqueues_only_the_combined_head(self):
        side = self.board_pair()
        remote = side / "intake-remote.git"
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["ready_label"], "lit-ready")
        self.assertEqual(record["direct"], "#1's full is PENDING")
        self.assertEqual(record["members"], self.members)
        self.assertEqual(record["tip"], self.tip)
        self.assertEqual(git(remote, "rev-parse", "refs/heads/" + self.branch), self.tip)
        self.assertEqual(git(self.remote, "for-each-ref", "--format=%(refname)", "refs/heads/lit"), "")

    def test_unlabelling_one_source_withdraws_the_batch_and_the_other_can_land(self):
        self.resume_from(self.board_pair())
        self.labels(1)
        self.prs[1]["commits"]["nodes"][0]["commit"]["status"]["contexts"][-1]["state"] = "SUCCESS"
        # The API still reports both ready refs. The withdrawal must win over that stale read.
        self.pulls([1, 2])
        self.prs[77].update(isInMergeQueue=True, mergeQueueEntry=dict(position=1))
        self.pulls([77])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False)
        ]))))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", reply={}))
        side = self.parity("--direct-context", "full", "tick")
        self.assertEqual(self.mutations(side), [
            dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", body=dict(state="closed"))
        ])
        self.assertEqual(self.landed_order(side), ["1"])
        for prefix in ("ready", "rejected"):
            self.assertEqual(self.refs(side, "refs/heads/lit/" + prefix), "")

    def test_unreadable_second_label_page_leaves_the_flight_intact(self):
        self.resume_from(self.board_pair())
        fake = FakeGitHub(self.root, REPO)
        self.addCleanup(fake.close)
        git(fake.remote, "fetch", str(self.remote), "refs/heads/*:refs/heads/*")
        before = git(fake.remote, "show-ref")
        fake.answer = lambda path: ((200, [dict(number=n) for n in range(101, 201)]) if path.endswith("page=1")
                                    else (403, dict(message="unavailable")))
        run = lit(self.root, fake.env(), "intake", REPO, "--context", CONTEXT, "--repo-dir", "cache.git", "tick")
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("unavailable", run.stderr)
        self.assertEqual(git(fake.remote, "show-ref"), before)

    def test_named_ready_survives_an_empty_label_scan(self):
        # Pause the drain following ready 1 2 with the two named pins aboard.
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.resume_from(self.board_pair(named=True))
        self.labels()
        self.pulls([1, 2])
        self.prs[77].update(isInMergeQueue=True, mergeQueueEntry=dict(position=1))
        self.pulls([77])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False)
        ]))))
        side = self.parity("tick")
        self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 2)
        self.assertEqual(self.mutations(side), [])

    def test_custom_label_withdrawal_before_a_wrapper_preserves_a_replacement_pin(self):
        self.pinned_batch()
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN,
                       ready_label="ship"))
        replacement = self.extra_pr(3)[1]
        git(self.remote, "update-ref", "refs/heads/lit/ready/2", replacement)
        self.labels(label="ship")
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[]))))
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "tick", "--label", "ship")
        self.assertEqual(self.mutations(side), [])
        self.assertEqual(self.refs(side, "refs/heads/lit"), f"refs/heads/lit/ready/2 {replacement}")
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "main"), self.base)

    def test_unlabelling_a_stacked_batch_keeps_its_named_predecessor(self):
        tip, _ = self.prepare_pipeline()
        self.labels(3, 4)
        self.resume_from(self.parity("--stack-depth", "1", "tick"))
        before = git(self.remote, "rev-parse", "refs/heads/lit/active/main")
        self.labels()
        self.pipeline_pulls(tip)
        self.gql("LitQueueChecks", dict(repository=dict(pullRequest=self.prs[77])))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/78", reply={}))
        side = self.parity("--stack-depth", "1", "tick")
        self.assertEqual(self.mutations(side), [
            dict(method="PATCH", path=f"/repos/{REPO}/pulls/78", body=dict(state="closed"))
        ])
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/lit/active/main"), before)
        self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 2)

    def test_a_tick_releases_the_pin_of_a_pr_whose_label_was_removed(self):
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1", [])
        side = self.parity("tick")
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def test_suspects_left_after_one_leaves_isolation_retry_together(self):
        # #2 was re-pushed while suspected, so its pin no longer names the suspected head.
        git(self.remote, "update-ref", "refs/heads/lit/ready/1", self.members[0][1])
        three = self.extra_pr(3)
        git(self.remote, "update-ref", "refs/heads/lit/ready/3", three[1])
        self.lock(dict(remaining=[[self.members[0]], [self.members[1]], [three]]), parent=self.base)
        for n in (1, 3):
            self.full_suite(n)
        self.pulls([1, 3])
        side = self.parity("--max-batch", "auto", "--direct-context", "full", "drain", "--no-wait")
        # Both land in one batch, not one isolation round each; the record keeps only the red history.
        self.assertEqual(self.landed_order(side), ["1", "3"])
        record = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record, dict(remaining=[], red=[0.0, 2.0]))
        self.assertEqual(self.refs(side, "refs/heads/lit/ready"), "")

    def lock(self, record, parent=None, ref="refs/heads/lit/active/main"):
        parent = parent or self.tip
        tree = git(self.remote, "rev-parse", parent + "^{tree}")
        lock = git(self.remote, "commit-tree", tree, "-p", parent, "-m", json.dumps(record))
        git(self.remote, "update-ref", ref, lock)

    def mutations(self, side):
        return json.loads((side / "intake-mutations.json").read_text())

    def returned(self, n):
        """The fixture replies for sending source n back to its author."""
        for leaf in ("comments", "labels"):
            self.rules.append(dict(method="POST", path=f"/repos/{REPO}/issues/{n}/{leaf}", reply={}))

    def refs(self, side, prefix):
        return git(side / "intake-remote.git", "for-each-ref", "--format=%(refname) %(objectname)", prefix)

    def test_a_closing_batch_swaps_the_rejected_pin_for_a_rejection_at_the_same_head(self):
        git(self.remote, "update-ref", "refs/heads/" + self.branch, self.tip)
        prior = self.extra_pr(3)[1]
        git(self.remote, "update-ref", "refs/heads/lit/rejected/1", prior)
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        # Source 1 failed alone; source 2 only rode along and is returned healthy.
        rejected = self.members[:1]
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN,
                       closing=dict(remove=self.members, pending=[], reject=rejected)))
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False, url="fixture")
        ]))))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", reply={}))
        side = self.parity("drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit").splitlines(), [
            f"refs/heads/lit/prior-rejections/{prior} {prior}",
            f"refs/heads/lit/rejected/1 {self.members[0][1]}",
        ])

    def test_tick_holds_out_a_rejected_head_batches_the_rest_and_readmits_after_a_new_push(self):
        (first, head1), (second, head2) = self.members
        git(self.remote, "update-ref", f"refs/heads/lit/rejected/{first}", head1)
        # Only source 2 is batched; the rejected source 1 is skipped with a line saying why.
        work = self.root / "work"
        git(work, "checkout", "-q", "-B", "solo", self.base)
        (work / "feature-2").write_text("2")
        git(work, "add", ".")
        git(work, "commit", "-qm", "topic 2")
        repo = Repo(self.remote)
        snapshot = dict(base=self.base, changes=[dict(number=second, head=head2, author="dev")])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            solo, _ = Engine(repo, self.root / "model").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
        self.prs[78] = self.pr(78, solo)
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n, _ in self.members])
        self.pulls([1, 2])
        self.pulls([second])
        self.pulls([78])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=78, state="OPEN", headRefOid=solo, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest=dict(mergeQueueEntry=dict(position=1))),
                 dict(pr="pr78", head=solo))
        side = self.parity("--max-batch", "auto", "tick")
        remote = side / "intake-remote.git"
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["members"], [self.members[1]])
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), f"refs/heads/lit/rejected/1 {head1}")
        self.assertNotIn("refs/heads/lit/ready/1", self.refs(side, "refs/heads/lit"))
        # parity() also proves both implementations print the same lines, skip notice included.

    def test_a_pushed_head_replaces_the_stale_rejection_and_is_pinned(self):
        (first, head1), _ = self.members
        previous = self.members[1][1]
        git(self.remote, "update-ref", f"refs/heads/lit/rejected/{first}", previous)
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=first, pull_request={})])
        self.pulls([first])
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest={}), dict(pr="pr1", head=head1))
        # The new push takes the PR back: the label lit put on it comes off.
        self.rules.append(dict(method="DELETE", path=f"/repos/{REPO}/issues/1/labels/lit-returned",
                               status=404, reply=dict(message="Label does not exist")))
        side = self.parity("--original-prs-only", "tick")
        self.assertIn(dict(method="DELETE", path=f"/repos/{REPO}/issues/1/labels/lit-returned", body=None),
                      self.mutations(side))
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), "")
        self.assertEqual(self.refs(side, "refs/heads/lit"), f"refs/heads/lit/prior-rejections/{previous} {previous}")

    def test_originals_and_exact_head_withdrawal(self):
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.pulls([1, 2])
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        for n, head in self.members:
            self.gql("enqueuePullRequest", dict(enqueuePullRequest={}), dict(pr=f"pr{n}", head=head))
        side = self.parity("--original-prs-only", "drain", "--no-wait")
        self.assertEqual(git(side / "intake-remote.git", "for-each-ref", "--format=%(refname)", "refs/heads/lit"), "")
        side = self.parity("withdraw", "1", self.members[0][1])
        self.assertEqual(git(side / "intake-remote.git", "for-each-ref", "--format=%(refname)", "refs/heads/lit"),
                         "refs/heads/lit/ready/2")
        # Run the normal CLI with no Python available, against the fixture remote itself.
        env = {"LIT_PYTHON": str(self.root / "unavailable"), "GIT_ALLOW_PROTOCOL": "file",
               "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": f"url.{self.remote}.insteadOf",
               "GIT_CONFIG_VALUE_0": f"https://github.com/{REPO}.git"}
        native = lit(self.root, env, "intake", REPO, "--context", CONTEXT, "--repo-dir", "native.git",
                     "withdraw", "1", self.members[0][1])
        self.assertEqual(native.returncode, 0, native.stdout + native.stderr)
        stale = lit(self.root, env, "intake", REPO, "--context", CONTEXT, "--repo-dir", "native.git",
                    "withdraw", "2", self.members[0][1])
        self.assertNotEqual(stale.returncode, 0)
        self.assertEqual(git(self.remote, "rev-parse", "refs/heads/lit/ready/2"), self.members[1][1])


    def test_report_counts_a_landed_batch_retries_and_trusted_source_latencies(self):
        from urllib.parse import urlencode
        git(self.remote, "update-ref", "refs/pull/77/head", self.tip)
        git(self.remote, "update-ref", "refs/heads/main", self.tip)
        merged = "2023-11-14T22:13:18Z"
        self.get("pulls/77", dict(base=dict(ref="main"), head=dict(sha=self.tip, ref=self.branch), created_at=WHEN))

        def page(endpoint, entries, **fields):
            query = urlencode(dict(fields, created=">=" + WHEN, per_page=100, page=1))
            self.get(endpoint + "?" + query, dict(total_count=len(entries), workflow_runs=entries))

        protected = dict(id=100, run_attempt=2, head_sha=self.tip, conclusion="success", html_url="fixture",
                         head_branch=f"gh-readonly-queue/main/pr-77-{self.tip}")
        page("actions/workflows/trusted-pr-validation.yml/runs", [protected], event="merge_group")
        page("actions/runs", [], branch=self.branch)
        self.gql("statusCheckRollup", dict(repository=dict(pullRequest=dict(state="MERGED",
                 mergeCommit=dict(oid=self.tip), mergedAt=merged, url="https://github.com/owner/repo/pull/77",
                 headRefName=self.branch, commits=dict(nodes=[dict(commit=dict(statusCheckRollup=None))])))))
        for n, h in self.members:
            self.get(f"pulls/{n}", dict(merged_at=merged, head=dict(sha=h)))
            self.get(f"commits/{h}/statuses?per_page=100&page=1",
                     [dict(context=CONTEXT, state="success", created_at=WHEN, creator=dict(login="github-actions[bot]"),
                           target_url=f"https://github.com/{REPO}/actions/runs/103")])
        self.gql("timelineItems(first:100", dict(repository=dict(pullRequest=dict(isInMergeQueue=False,
                 timelineItems=dict(nodes=[dict(__typename="AddedToMergeQueueEvent", createdAt=WHEN)],
                                    pageInfo=dict(hasNextPage=False, endCursor=None))))))
        self.parity("report", "77", "--since", WHEN)

    def test_empty_tick_and_resuming_a_persisted_closure(self):
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1", [])
        self.parity("tick")
        git(self.remote, "update-ref", "refs/heads/" + self.branch, self.tip)
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        record = dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN,
                      closing=dict(remove=self.members, pending=[]))
        tree = git(self.remote, "rev-parse", self.tip + "^{tree}")
        lock = git(self.remote, "commit-tree", tree, "-p", self.tip, "-m", json.dumps(record))
        git(self.remote, "update-ref", "refs/heads/lit/active/main", lock)
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False, url="fixture")
        ]))))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", reply={}))
        side = self.parity("drain", "--no-wait")
        self.assertEqual(git(side / "intake-remote.git", "for-each-ref", "--format=%(refname)", "refs/heads/lit"), "")


    def full_suite(self, n, state="SUCCESS"):
        status = dict(self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0], context="full",
                      state=state, targetUrl=f"https://github.com/{REPO}/actions/runs/124")
        self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"].append(status)

    def pinned_batch(self, started=WHEN):
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=started))

    def prepare_pipeline(self, *, replace_tail=False, create=True, **observed):
        self.pinned_batch()
        fresh = [self.extra_pr(n) for n in (3, 4)]
        for n, head in fresh:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
            self.full_suite(n)
        repo = Repo(self.remote)
        snapshot = dict(base=self.base, changes=[dict(number=n, head=h, author="dev") for n, h in fresh])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            tip, _ = Engine(repo, self.root / "next").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
        self.prs[78] = self.pr(78, tip)
        self.full_suite(78)
        self.prs[77].update(isInMergeQueue=True, mergeQueueEntry=dict(position=1, state="AWAITING_CHECKS", headCommit=dict(oid=self.tip)))
        self.gql("LitQueueChecks", dict(repository=dict(pullRequest=self.prs[77])))
        self.pipeline_pulls(tip, create=create, **observed)
        tail = dict(pullRequest=dict(number=77, headRefOid=self.base if replace_tail else self.tip), headCommit=dict(oid=self.tip))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[tail])))))
        if not replace_tail:
            self.gql("enqueuePullRequest", dict(enqueuePullRequest={}), dict(pr="pr78", head=tip))
        return tip, fresh

    def pipeline_pulls(self, tip, *, create=False, previous="OPEN", removed=None, following="OPEN"):
        for numbers in ([1, 2], [3, 4], [77], [78]):
            self.pulls(numbers)
        for n, head, state in [(77, self.tip, previous), (78, tip, following)]:
            branch = f"codex/ci/lit-v1/{self.base}/{head}"
            pr = dict(number=n, state=state, headRefOid=head, isCrossRepository=False, url="fixture", mergedAt=WHEN)
            self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[pr]))),
                     dict(owner="owner", name="repo", base="main", head=branch))
            if create and n == 78:
                prior = self.rules[-1]
                prior["replies"] = [dict(data=dict(repository=dict(pullRequests=dict(nodes=[])))), prior.pop("reply")]
                self.gql("repository(owner:$o,name:$n){id}", dict(repository=dict(id="repo-id")))
                self.gql("draft:$draft", dict(createPullRequest=dict(pullRequest=dict(url="fixture"))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=removed or [])))))

    def resume_from(self, side):
        previous_remote = self.root / ("saved-" + side.parent.name)
        self.remote.rename(previous_remote)
        shutil.copytree(side / "intake-remote.git", self.remote)
        self.rules.clear()

    def test_healthy_successor_enters_the_native_queue_before_its_predecessor_lands(self):
        tip, fresh = self.prepare_pipeline()
        for n, head in fresh:
            git(self.remote, "update-ref", "-d", f"refs/heads/lit/ready/{n}", head)
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n, _ in fresh])
        side = self.parity("--max-batch", "auto", "--direct-context", "full", "--stack-depth", "1", "tick")
        staged = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/parallel/main"))
        self.assertEqual(staged["members"], fresh)
        self.assertEqual(staged["successor_of"], dict(headRefOid=self.tip, number=77))
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "main"), self.base)
        self.assertIn("enqueuePullRequest", json.dumps(self.mutations(side)))
        self.assertIn("createPullRequest", json.dumps(self.mutations(side)))

        self.resume_from(side)
        git(self.remote, "update-ref", "refs/heads/main", self.tip)
        self.prs[78].update(isInMergeQueue=True, mergeQueueEntry=dict(position=1, headCommit=dict(oid=tip)))
        self.pipeline_pulls(tip, previous="MERGED")
        self.gql("LitQueueChecks", dict(repository=dict(pullRequest=self.prs[78])))
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")
        current = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(current["tip"], tip)
        self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 2)
        self.resume_from(side)
        tree = git(self.remote, "merge-tree", "--write-tree", self.tip, tip)
        landed = git(self.remote, "commit-tree", tree, "-p", self.tip, "-p", tip, "-m", "protected group")
        git(self.remote, "update-ref", "refs/heads/main", landed)
        self.pipeline_pulls(tip, previous="MERGED", following="MERGED")
        side = self.parity("drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def test_without_stack_depth_a_ready_source_waits_for_the_flight_ahead(self):
        # The default is the one-flight-at-a-time behaviour: nothing is cut or submitted behind the flight.
        tip, fresh = self.prepare_pipeline()
        side = self.parity("--max-batch", "auto", "--direct-context", "full", "drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")
        self.assertNotIn("enqueuePullRequest", json.dumps(self.mutations(side)))
        self.assertNotIn("createPullRequest", json.dumps(self.mutations(side)))
        self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 4)

    def lane(self, **observed):
        """P in the native queue with its group and a successor in the parallel lane that was
        enqueued while staged."""
        tip, fresh = self.prepare_pipeline(create=False, **observed)
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{self.base}/{tip}", tip)
        self.lock(dict(base=self.base, tip=tip, members=fresh, remaining=[], started=WHEN, stacked=True,
                       successor_of=dict(headRefOid=self.tip, number=77)), parent=tip, ref="refs/heads/lit/parallel/main")
        return tip, fresh

    def held_lane(self, side):
        """Nothing was closed, returned or promoted: the lane and the primary record are as they were."""
        self.assertEqual(self.mutations(side), [])
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), "")
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/lit/parallel/main"),
                         git(self.remote, "rev-parse", "refs/heads/lit/parallel/main"))
        self.assertEqual(json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B",
                                        "refs/heads/lit/active/main"))["tip"], self.tip)

    def test_a_successor_that_merged_while_its_predecessor_is_unsettled_is_not_accounted_yet(self):
        self.lane(following="MERGED")
        self.held_lane(self.parity("drain", "--no-wait"))

    def test_a_successor_with_a_conflict_waits_for_its_predecessor_before_recollecting(self):
        self.lane()
        self.prs[78]["mergeStateStatus"] = "DIRTY"
        self.held_lane(self.parity("drain", "--no-wait"))

    def test_a_successor_with_a_red_status_waits_for_its_predecessor_before_blame(self):
        self.lane()
        self.prs[78]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "FAILURE"
        self.held_lane(self.parity("drain", "--no-wait"))

    def test_a_successor_the_queue_removed_waits_for_its_predecessor_before_blame(self):
        self.lane(removed=[dict(id="r1", reason="failed_checks")])
        self.held_lane(self.parity("drain", "--no-wait"))

    def test_a_promoted_successor_carries_the_predecessors_pending_groups_and_red_counts(self):
        tip, fresh = self.lane()
        pending = [[self.members[0]], [self.members[1]]]
        # P went red and split: it has no flight of its own, only suspect groups and red counts.
        self.lock(dict(remaining=pending, red=[1.0, 2.0]))
        side = self.parity("drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")
        current = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual((current["tip"], current["members"]), (tip, fresh))
        self.assertEqual((current["remaining"], current["red"], current["fresh"]), (pending, [1.0, 2.0], True))

    def solo_flight(self, removed, **record):
        """A one-source flight (#78) that the native queue removed once, for `removed`."""
        from zipfile import ZipFile, ZIP_DEFLATED
        n, head = self.members[0]
        repo = Repo(self.remote)
        snapshot = dict(base=self.base, changes=[dict(number=n, head=head, author="dev")])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            solo, _ = Engine(repo, self.root / "solo").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{self.base}/{solo}", solo)
        git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.lock(dict(base=self.base, tip=solo, members=[[n, head]], remaining=[], started=WHEN, **record), parent=solo)
        self.prs[78] = self.pr(78, solo)
        self.pulls([n])
        self.pulls([78])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=78, state="OPEN", headRefOid=solo, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=removed)))))
        self.get("actions/runs?event=merge_group&per_page=100", dict(workflow_runs=[]))
        zip_path = f"repos/{REPO}/actions/artifacts/212/zip"
        self.get("actions/runs/123/artifacts?per_page=100&page=1", dict(artifacts=[
            dict(name="lit-tests", expired=False, archive_download_url=zip_path)]))
        with ZipFile(self.root / "solo.zip", "w", compression=ZIP_DEFLATED) as archive:
            archive.writestr("suite/result.json", json.dumps(dict(job="suite", failed_reads={
                "test_1": dict(tracked=["feature-1"], absent=[], listings=[])})))
        self.rules.append(dict(method="GET", path="/" + zip_path, file="solo.zip"))
        self.returned(n)
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/78", reply={}))

    def test_tick_reconstructs_each_pending_lane_once_and_counts_neither_as_waiting(self):
        now = datetime.now(timezone.utc).isoformat()
        self.pinned_batch(now)
        member = self.extra_pr(3)
        git(self.remote, "update-ref", "refs/heads/lit/ready/3", member[1])
        repo = Repo(self.remote)
        snapshot = dict(base=self.base, changes=[dict(number=3, head=member[1], author="dev")])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            tip, _ = Engine(repo, self.root / "lane").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=now, isolating=True))
        self.lock(dict(base=self.base, tip=tip, members=[member], remaining=[], started=now),
                  parent=tip, ref="refs/heads/lit/parallel/main")
        self.prs[78] = self.pr(78, tip)
        for n in (77, 78):
            self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        fake = FakeGitHub(self.root, REPO)
        self.addCleanup(fake.close)
        git(fake.remote, "fetch", str(self.remote), "refs/heads/*:refs/heads/*")
        before = git(fake.remote, "show-ref")

        def graphql(query, variables):
            if "pullRequests(baseRefName:" in query:
                n = 77 if variables["head"].endswith(self.tip) else 78
                result = dict(pullRequests=dict(nodes=[self.prs[n]]))
            else:
                result = {}
                for n, pr in self.prs.items():
                    if f"p{n}:pullRequest" in query:
                        result[f"p{n}"] = dict(pr, lastRemoval=dict(nodes=[]))
                        result[f"r{n}"] = dict(target=dict(oid=pr["headRefOid"]))
            return dict(data=dict(repository=result))

        fake.graphql = graphql
        fake.answer = lambda path: (200, []) if "/issues?" in path else (404, {})
        trace = self.root / "git-events"
        env = dict(fake.env(), LIT_GITHUB_API="graphql", GIT_ALLOW_PROTOCOL="file", GIT_TRACE2_EVENT=trace.as_posix())
        run = lit(self.root, env, "intake", REPO, "--context", CONTEXT, "--repo-dir", "cache.git", "tick")
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertEqual(run.stdout.count("batch checks PENDING"), 2)
        self.assertIn(f"nothing else is ready; flight {tip[:12]} is checking #3 in parallel.", run.stdout)
        self.assertIn("| 0 at the gate", run.stdout)
        self.assertEqual(git(fake.remote, "show-ref"), before)
        starts = [row["argv"] for line in trace.read_text(encoding="utf-8").splitlines()
                  if (row := json.loads(line))["event"] == "start"]
        walks = [args[-1] for args in starts if "--first-parent" in args and "--reverse" in args]
        self.assertCountEqual(walks, [f"{self.base}..{head}" for head in (self.tip, tip)])

    def test_pending_batch_reads_an_empty_removal_page_with_its_status(self):
        self.pinned_batch(datetime.now(timezone.utc).isoformat())
        fake = FakeGitHub(self.root, REPO)
        self.addCleanup(fake.close)
        git(fake.remote, "fetch", str(self.remote), "refs/heads/*:refs/heads/*")
        before = git(fake.remote, "show-ref")
        self.prs[77]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        calls = []

        def graphql(query, variables):
            if "pullRequests(baseRefName:" in query:
                calls.append("wrapper")
                result = dict(pullRequests=dict(nodes=[self.prs[77]]))
            elif "p77:pullRequest" in query:
                calls.append("status")
                pr = dict(self.prs[77])
                if "lastRemoval:timelineItems" in query and "REMOVED_FROM_MERGE_QUEUE_EVENT" in query:
                    pr["lastRemoval"] = dict(nodes=[])
                result = dict(p77=pr, r77=None)
            elif "p1:pullRequest" in query:
                calls.append("sources" if "timelineItems" not in query else "extra history")
                result = dict(p1=self.prs[1], p2=self.prs[2])
                for n, head in self.members:
                    result[f"r{n}"] = dict(target=dict(oid=head))
            else:
                calls.append("extra lookup")
                result = dict(pullRequest=dict(timelineItems=dict(nodes=[])))
            return dict(data=dict(repository=result))

        fake.graphql = graphql
        env = dict(fake.env(), LIT_GITHUB_API="graphql", GIT_ALLOW_PROTOCOL="file")
        run = lit(self.root, env, "intake", REPO, "--context", CONTEXT, "--repo-dir", "cache.git",
                  "drain", "--no-wait")
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("batch checks PENDING", run.stdout)
        self.assertEqual(calls, ["wrapper", "sources", "status"])
        self.assertEqual(git(fake.remote, "show-ref"), before)

    def test_green_wrapper_rechecks_removal_even_after_an_empty_page(self):
        # The queue removed the batch after the wrapper lookup, before re-admission.
        self.solo_flight([dict(id="r1", reason="failed_checks")])
        self.prs[78]["lastRemoval"] = dict(nodes=[])
        side = self.parity("drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), self.base)
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), f"refs/heads/lit/rejected/1 {self.members[0][1]}")
        self.assertNotIn("enqueuePullRequest", json.dumps(self.mutations(side)))

    def test_pending_wrapper_still_handles_a_reported_removal(self):
        self.solo_flight([dict(id="r1", reason="failed_checks")])
        self.prs[78]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        for history in (None, dict(nodes=[dict(__typename="RemovedFromMergeQueueEvent")])):
            with self.subTest(history=history):
                self.prs[78]["lastRemoval"] = history
                side = self.parity("drain", "--no-wait")
                self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), f"refs/heads/lit/rejected/1 {self.members[0][1]}")

    def test_a_flight_that_flew_stacked_confirms_its_first_removal_once(self):
        self.solo_flight([dict(id="r1", reason="failed_checks")], stacked=True, successor_of=dict(headRefOid=self.base, number=76))
        # The first removal is only noted; the next look re-admits the green wrapper instead of blaming.
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest={}), dict(pr="pr78", head=json.loads(
            git(self.remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))["tip"]))
        side = self.parity("drain", "--no-wait")
        kept = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(kept["confirm_removal"], "r1")
        self.assertIn("enqueuePullRequest", json.dumps(self.mutations(side)))
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), "")

    def test_a_second_removal_blames_the_flights_own_sources(self):
        self.solo_flight([dict(id="r2", reason="failed_checks")], stacked=True, confirm_removal="r1",
                         successor_of=dict(headRefOid=self.base, number=76))
        side = self.parity("drain", "--no-wait")
        n, head = self.members[0]
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), f"refs/heads/lit/rejected/{n} {head}")
        self.assertIn("/pulls/78", json.dumps(self.mutations(side)))

    def test_a_promoted_flight_that_never_flew_stacked_blames_its_own_failure_at_once(self):
        # successor_of alone (it was promoted before it was ever enqueued) buys no confirmation run.
        self.solo_flight([dict(id="r1", reason="failed_checks")], successor_of=dict(headRefOid=self.base, number=76))
        side = self.parity("drain", "--no-wait")
        n, head = self.members[0]
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), f"refs/heads/lit/rejected/{n} {head}")

    def test_auto_holds_the_stack_when_the_flight_in_the_air_is_likely_to_go_red_and_stacks_when_not(self):
        self.prepare_pipeline()
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN, red=[3.0, 3.0]))
        side = self.parity("--direct-context", "full", "--stack-depth", "auto", "drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")
        self.assertEqual(self.mutations(side), [])

    def test_auto_stacks_while_the_flight_in_the_air_is_unlikely_to_go_red(self):
        self.prepare_pipeline()
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN, red=[0.0, 40.0]))
        side = self.parity("--direct-context", "full", "--stack-depth", "auto", "drain", "--no-wait")
        self.assertIn("successor_of", git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/parallel/main"))

    def test_plan_mode_names_what_it_would_stack_and_cuts_nothing(self):
        self.prepare_pipeline()
        side = self.parity("--direct-context", "full", "--stack-depth", "plan", "drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")
        self.assertEqual(self.mutations(side), [])
        self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 4)

    def test_a_deeper_stack_is_refused(self):
        run = lit(self.root, {}, "intake", REPO, "--context", CONTEXT, "--stack-depth", "2", "drain")
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("expected auto, plan, 0 or 1; deeper stacks are not supported yet", run.stdout + run.stderr)

    def test_replaced_predecessor_holds_green_successor_and_a_withdrawal_closes_it(self):
        tip, _ = self.prepare_pipeline(replace_tail=True)
        side = self.parity("--stack-depth", "1", "drain", "--no-wait")
        self.assertNotIn("enqueuePullRequest", json.dumps(self.mutations(side)))
        self.resume_from(side)
        self.prs[3]["reviewDecision"] = "CHANGES_REQUESTED"
        self.pipeline_pulls(tip)
        self.gql("LitQueueChecks", dict(repository=dict(pullRequest=self.prs[77])))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/78", reply={}))
        # Only the changed source remains pinned for recollection in this pass.
        git(self.remote, "update-ref", "-d", "refs/heads/lit/ready/4")
        side = self.parity("drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")
        self.assertIn("/pulls/78", json.dumps(self.mutations(side)))
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), "")

    def test_promoted_successor_rechecks_a_speculative_failure_before_returning_sources(self):
        tip, fresh = self.prepare_pipeline()
        side = self.parity("--stack-depth", "1", "drain", "--no-wait")
        self.resume_from(side)
        self.pipeline_pulls(tip, previous="CLOSED", removed=[dict(id="old-ejection", reason="failed_checks")])
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest={}), dict(pr="pr78", head=tip))
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        current = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual((current["members"], current["confirm_removal"]), (fresh, "old-ejection"))
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), "")
        self.assertIn("enqueuePullRequest", json.dumps(self.mutations(side)))

    def test_a_batch_whose_prs_passed_the_full_suite_lands_on_main_itself(self):
        self.pinned_batch()
        self.full_suite(1)
        self.full_suite(2)
        self.pulls([1, 2])
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), self.tip)
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def extra_pr(self, n, parent=None):
        work = self.root / f"work{n}"
        git(self.root, "clone", "-q", str(self.remote), str(work))
        if parent:
            git(work, "fetch", "-q", "origin", parent)
        git(work, "checkout", "-q", "-B", f"pr-{n}", parent or self.base)
        (work / f"feature-{n}").write_text(str(n))
        git(work, "add", ".")
        git(work, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", f"topic {n}")
        head = git(work, "rev-parse", "HEAD")
        git(work, "push", "-q", str(self.remote), f"HEAD:refs/pull/{n}/head")
        self.prs[n] = self.pr(n, head)
        return [n, head]

    def landed_order(self, side):
        log = git(side / "intake-remote.git", "log", "--reverse", "--format=%s", "refs/heads/main")
        return [line.split()[-1] for line in log.splitlines() if line.startswith("topic")]

    def failed_pair(self, fresh):
        """The state after the batch of #1 and #2 failed and was halved, with `fresh` PRs also ready."""
        ready = [*self.members, *(self.extra_pr(n) for n in fresh)]
        for n, head in ready:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        for n, _ in ready:
            self.full_suite(n)
        if fresh:
            self.pulls(fresh)  # the fresh round asks about all of them before sizing the batch
        for n, _ in ready:
            self.pulls([n])
        self.lock(dict(remaining=[[self.members[0]], [self.members[1]]]), parent=self.base)

    def test_a_ready_pr_that_never_failed_goes_between_suspect_halves(self):
        self.failed_pair([3, 4])
        side = self.parity("--max-batch", "1", "--direct-context", "full", "drain", "--no-wait")
        self.assertEqual(self.landed_order(side), ["3", "1", "4", "2"])
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def pending_peer(self, parent=None):
        repo, (_, head) = Repo(self.remote), self.extra_pr(3, parent)
        git(self.remote, "update-ref", "refs/heads/lit/ready/3", head)
        snapshot = dict(base=self.base, changes=[dict(number=3, head=head, author="dev")])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            tip, _ = Engine(repo, self.root / "lane").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
        self.lock(dict(base=self.base, tip=tip, members=[[3, head]], remaining=[], started=WHEN, direct="no full status"),
                  parent=tip, ref="refs/heads/lit/parallel/main")
        self.prs[78] = dict(self.pr(78, tip), isInMergeQueue=True)
        self.pulls([78])
        self.pulls([3])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=78, state="OPEN", headRefOid=tip, isCrossRepository=False, url="fixture")
        ]))))
        return head

    def test_ready_prs_take_their_turn_while_the_parallel_lane_is_busy(self):
        """#1 and #2 are left to be tested apart, #3 is on its way in the other lane, and #4 and #5 wait."""
        self.pending_peer()
        self.failed_pair([4, 5])
        side = self.parity("--max-batch", "4", "--direct-context", "full", "drain", "--no-wait")
        self.assertEqual(self.landed_order(side), ["4", "5", "1", "2"])
        self.assertTrue(self.refs(side, "refs/heads/lit/parallel"))

    def test_withdrawing_the_last_suspects_does_not_reclaim_the_parallel_pr(self):
        head = self.pending_peer()
        self.failed_pair([])
        for n, _ in self.members:
            git(self.remote, "update-ref", "-d", f"refs/heads/lit/ready/{n}")
        before = git(self.remote, "show-ref")
        side = self.parity("drain", "--no-wait")
        self.assertEqual(git(side / "intake-remote.git", "show-ref"), before)
        self.assertIn(head, self.refs(side, "refs/heads/lit/ready"))

    def test_fresh_turn_skips_the_peers_descendants_and_siblings_before_sizing(self):
        common = self.extra_pr(8)[1]
        peer = self.pending_peer(common)
        for n, parent in [(4, peer), (5, common)]:
            _, head = self.extra_pr(n, parent)
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
            self.full_suite(n)
        self.failed_pair([6])
        side = self.parity("--max-batch", "1", "--direct-context", "full", "drain", "--no-wait")
        self.assertEqual(self.landed_order(side), ["6", "1", "2"])
        self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 3)
        self.assertTrue(self.refs(side, "refs/heads/lit/parallel"))

    def test_a_malformed_peer_defers_fresh_prs_but_not_reserved_suspects(self):
        self.failed_pair([4])
        self.lock(dict(members=[], remaining=[]), parent=self.base, ref="refs/heads/lit/parallel/main")
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        self.assertEqual(self.landed_order(side), ["1", "2"])
        self.assertIn(self.prs[4]["headRefOid"], self.refs(side, "refs/heads/lit/ready"))

    def test_the_suspect_half_goes_first_when_no_other_pr_is_ready(self):
        self.failed_pair([])
        side = self.parity("--max-batch", "1", "--direct-context", "full", "drain", "--no-wait")
        self.assertEqual(self.landed_order(side), ["1", "2"])
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def test_a_healthy_singleton_lands_while_the_suspect_wrapper_is_still_checking(self):
        self.parallel_singleton(False)

    def test_a_member_of_the_failed_batch_lands_while_its_sibling_is_still_checking(self):
        self.parallel_singleton(True)

    def test_a_landing_in_the_parallel_lane_leaves_no_record_of_its_red_counts(self):
        # One would hold both lanes up for good: it names no batch.
        self.parallel_singleton(False, "--stack-depth", "auto")

    def test_red_counts_that_an_older_version_left_in_the_parallel_lane_are_cleared(self):
        self.lock(dict(remaining=[], red=[0, 1]), parent=self.base, ref="refs/heads/lit/parallel/main")
        side = self.parity("drain", "--no-wait")
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")

    def parallel_singleton(self, sibling, *options):
        self.pinned_batch()
        parent = self.members[0][1]
        if sibling:
            middle = self.extra_pr(6)[1]
            rejected = self.extra_pr(7, middle)[1]
            git(self.remote, "update-ref", f"refs/heads/lit/prior-rejections/{rejected}", rejected)
            parent = middle
        stacked = self.extra_pr(3, parent)
        fresh = self.extra_pr(4)
        self.lock(dict(base=self.base, tip=self.tip, members=self.members,
                       remaining=[[fresh]] if sibling else [], started=WHEN,
                       direct="no full status", isolating=True))
        for n, head in (stacked, fresh):
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
            self.full_suite(n)
        self.prs[77]["isInMergeQueue"] = True
        self.pulls([1, 2])
        self.pulls([4])
        self.pulls([77])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False, url="fixture")
        ]))))
        side = self.parity("--direct-context", "full", *options, "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(self.landed_order(side), ["4"])
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["tip"], self.tip)
        self.assertEqual(record["remaining"], [])
        self.assertEqual(self.refs(side, "refs/heads/lit/parallel"), "")
        self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 3)

    def test_an_unverifiable_companion_does_not_block_a_reserved_primary_group(self):
        self.failed_pair([])
        self.lock(dict(members=[], remaining=[]), parent=self.base, ref="refs/heads/lit/parallel/main")
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        self.assertEqual(self.landed_order(side), ["1", "2"])
        self.assertTrue(self.refs(side, "refs/heads/lit/parallel"))

    def test_an_isolated_sibling_with_a_changed_tree_waits_for_protected_validation(self):
        member, (_, base) = self.members
        git(self.remote, "update-ref", "refs/heads/main", base)
        git(self.remote, "update-ref", "refs/heads/lit/ready/1", member[1])
        self.full_suite(1)
        repo = Repo(self.remote)
        snapshot = dict(base=base, changes=[dict(number=1, head=member[1], author="dev")])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            tip, _ = Engine(repo, self.root / "sibling").batch(base, verified_changes(repo, snapshot), lambda _: "model")
        self.lock(dict(base=base, tip=tip, members=[member], remaining=[], started=WHEN, isolated_sibling=True),
                  parent=tip, ref="refs/heads/lit/parallel/main")
        self.prs[78] = dict(self.pr(78, tip), isInMergeQueue=True)
        self.pulls([1])
        self.pulls([78])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=78, state="OPEN", headRefOid=tip, isCrossRepository=False, url="fixture")
        ]))))
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/parallel/main"))
        self.assertEqual(record["direct"], "isolated source requires its exact combined tree")
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), base)

    def test_a_pr_without_the_full_suite_sends_the_batch_through_the_queue(self):
        # The batch stays in the air, so both languages also print the in-flight "Flight board" line.
        self.pinned_batch()
        self.full_suite(1)
        self.pulls([1, 2])
        self.pulls([77])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest=dict(mergeQueueEntry=dict(position=1))),
                 dict(pr="pr77", head=self.tip))
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), self.base)
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["direct"], "#2 has no full status")

    def test_a_batch_pr_that_passed_the_full_suite_on_current_main_lands_on_main_itself(self, **record):
        # The members carry only the fast status; the batch PR itself passed the full suite at its tip.
        git(self.remote, "update-ref", "refs/heads/" + self.branch, self.tip)
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN,
                       **(record or dict(direct="#1 has no full status"))))
        self.full_suite(77)
        self.pulls([1, 2])
        self.pulls([77])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), self.tip)
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def test_a_batch_cut_behind_one_that_failed_still_lands_on_its_own_full_suite(self):
        # It was promoted when the batch ahead left the queue, and main has not moved.
        self.test_a_batch_pr_that_passed_the_full_suite_on_current_main_lands_on_main_itself(
            successor_of=dict(headRefOid="c" * 40, number=76))

    def queued_alone(self, tip):
        """Fixture replies for a batch the direct path refused: its PR is opened and enqueued."""
        self.prs[77] = self.pr(77, tip)
        self.pulls([77])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=tip, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest=dict(mergeQueueEntry=dict(position=1))),
                 dict(pr="pr77", head=tip))

    def lone_batch(self, base, member):
        """A batch of one pinned source built on `base`; its tip."""
        git(self.remote, "update-ref", f"refs/heads/lit/ready/{member[0]}", member[1])
        repo = Repo(self.remote)
        snapshot = dict(base=base, changes=[dict(number=member[0], head=member[1], author="dev")])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            tip, _ = Engine(repo, self.root / "lone").batch(base, verified_changes(repo, snapshot), lambda _: "model")
        self.lock(dict(base=base, tip=tip, members=[member], remaining=[], started=WHEN), parent=tip)
        return tip

    def advance_main(self):
        """Another change lands on main after the PRs branched off; the new tip."""
        self.advances = getattr(self, "advances", 0) + 1
        work = self.root / f"elsewhere-{self.advances}"
        git(self.root, "clone", "-q", str(self.remote), str(work))
        (work / "elsewhere").write_text(f"a file no PR touches, {self.advances}")
        git(work, "add", ".")
        git(work, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "elsewhere")
        git(work, "push", "-q", str(self.remote), "HEAD:main")
        return git(work, "rev-parse", "HEAD")

    def test_exact_drift_lands_a_lone_pr_whose_tested_tree_is_the_tree_that_lands(self):
        tip = self.lone_batch(self.base, self.members[0])
        self.full_suite(1)
        self.pulls([1])
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), tip)
        self.assertEqual(git(remote, "rev-parse", tip + "^{tree}"), git(remote, "rev-parse", self.members[0][1] + "^{tree}"))

    def test_exact_drift_tests_again_a_pr_whose_head_lacks_what_main_gained(self):
        # Main gained a change in a file the PR never touches: the file rule would land it untested.
        moved = self.advance_main()
        tip = self.lone_batch(moved, self.members[0])
        self.full_suite(1)
        self.pulls([1])
        self.queued_alone(tip)
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), moved)
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["direct"], "#1's full ran on a tree without what main gained since, so it is tested again")

    def queued_batch_with_proven_waiter(self):
        # #2 is ready on current main, but moving main would restart #1's protected group.
        one, two = self.members
        first = self.lone_batch(self.base, one)
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{self.base}/{first}", first)
        git(self.remote, "update-ref", "refs/heads/lit/ready/2", two[1])
        self.lock(dict(base=self.base, tip=first, members=[one], remaining=[], started=WHEN,
                       direct="full pending"), parent=first)
        self.full_suite(2)
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n in (1, 2)])
        self.pulls([1, 2])
        return dict(number=77, state="OPEN", headRefOid=first, isCrossRepository=False, url="fixture")

    def test_protected_group_skips_the_overtake_probe(self):
        # Deliberately no standalone read of #2. A speculative probe would exhaust the replay.
        wrapper = self.queued_batch_with_proven_waiter()
        first = wrapper["headRefOid"]
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[wrapper]))))
        entry = dict(state="AWAITING_CHECKS", headCommit=dict(oid=first))
        self.prs[77] = dict(self.pr(77, first), isInMergeQueue=True, mergeQueueEntry=entry)
        self.pulls([77])
        before = git(self.remote, "show-ref")
        for position in (1, 2):
            with self.subTest(position=position):
                entry["position"] = position
                side = self.parity("--direct-context", "full", "--direct-drift", "none", "tick", "--freshen")
                self.assertEqual(git(side / "intake-remote.git", "show-ref"), before)
                self.assertEqual(self.mutations(side), [])

    def test_group_assigned_while_checking_the_waiter_blocks_overtaking(self):
        wrapper = self.queued_batch_with_proven_waiter()
        tip = wrapper["headRefOid"]
        self.pulls([2])
        waiting = dict(position=1, state="AWAITING_CHECKS", headCommit=None)
        assigned = dict(waiting, headCommit=dict(oid=tip))
        self.air(tip, ("trusted", "success", WHEN, None))
        # GitHub assigns the group after advance sees the queued PR without a group.
        # It is visible on the final wrapper lookup or a fresh read by number.
        guarded = dict(wrapper, isInMergeQueue=True, mergeQueueEntry=assigned)
        nodes = []
        self.gql("isInMergeQueue mergeQueueEntry{headCommit{oid}}",
                 dict(repository=dict(pullRequests=dict(nodes=nodes))))
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[wrapper]))))
        self.prs[77] = dict(self.pr(77, tip), isInMergeQueue=True, mergeQueueEntry=waiting)
        self.pulls([77])
        rule = self.rules[-1]
        refreshed = dict(self.prs[77], mergeQueueEntry=assigned)
        rule["replies"] = [rule.pop("reply"),
                           dict(data=dict(repository=dict(p77=refreshed, r77=dict(target=dict(oid=tip)))))]
        before = git(self.remote, "show-ref")
        for fallback in (False, True):
            with self.subTest(fallback=fallback):
                # A REST wrapper list carries no queue fields.
                nodes[:] = [wrapper if fallback else guarded]
                side = self.parity("--direct-context", "full", "--direct-drift", "none", "tick", "--freshen")
                self.assertEqual(git(side / "intake-remote.git", "show-ref"), before)
                self.assertEqual(self.mutations(side), [])

    def test_a_proven_pr_lands_ahead_of_the_batch_in_flight_and_the_batch_is_recollected(self):
        self.check_proven_pr_overtakes(queued=False)

    def test_a_queued_batch_without_a_group_can_still_be_overtaken(self):
        self.check_proven_pr_overtakes(queued=True)

    def test_a_proven_pr_can_pass_a_stalled_retry_after_the_hold_expires(self):
        self.check_proven_pr_overtakes(queued=False, expired=True)

    def air(self, commit, *checks, jobs=(), run=123, required=(), runs=(), unseen=0):
        """What GitHub shows of the checks on `commit`, each a (name, state, begun, ended), and of the
        `jobs` of the `run` its commit statuses name. A state in small letters is a commit status, and a
        name with a slash another service's. The branch requires those in `required`. Each check is on a
        page of its own. `runs` are those for the commit, each a (state, the states of its jobs). So many
        more jobs of `run` are `unseen`, on another page."""
        page = f"https://github.com/{REPO}/actions/runs/{run}"
        nodes = [dict(context=name, state=state.upper(), createdAt=begun, targetUrl="fixture" if "/" in name else page,
                      isRequired=name in required) if state.islower() else
                 dict(name=name, status="COMPLETED" if ended else state, conclusion=state if ended else None,
                      startedAt=begun, completedAt=ended, detailsUrl=page + "/job/1", isRequired=name in required)
                 for name, state, begun, ended in checks]
        n = next((n for n, pr in self.prs.items() if pr["headRefOid"] == commit), 77)
        for i, node in enumerate(nodes):
            more = dict(hasNextPage=i + 1 < len(nodes), endCursor=f"page-{i + 1}")
            self.gql("query AirGuard", dict(repository=dict(object=dict(statusCheckRollup=dict(
                contexts=dict(nodes=[node], pageInfo=more))))),
                dict(o="owner", r="repo", oid=commit, n=n, after=f"page-{i}" if i else None))
        self.get(f"actions/runs/{run}/jobs?per_page=100", dict(total_count=len(jobs) + unseen, jobs=[
            dict(name=name, status="completed" if ended else state, conclusion=state if ended else None,
                 started_at=begun, completed_at=ended) for name, state, begun, ended in jobs]))
        self.get(f"actions/runs?head_sha={commit}&per_page=100",
                 dict(workflow_runs=[dict(id=n, status=status) for n, (status, _) in enumerate(runs, 300)]))
        for n, (_, states) in enumerate(runs, 300):
            self.get(f"actions/runs/{n}/jobs?per_page=100", dict(jobs=[dict(name="test", status=s) for s in states]))

    PENDING = ("trusted", "pending", "2023-11-14T22:12:00Z", None)

    def aloft(self, started=WHEN):
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=started,
                       direct="2 PRs aboard: an exact landing takes one PR whose full ran on the tree that lands"))

    def flight_of_two(self, ready=3, started=WHEN):
        """#1 and #2 are being tested together. #3 passed its full suite on main's tip."""
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        if ready == 3:
            git(self.remote, "update-ref", "refs/heads/lit/ready/3", self.extra_pr(3)[1])
            self.pulls([3])
        git(self.remote, "update-ref", "refs/heads/" + self.branch, self.tip)
        self.aloft(started)
        self.full_suite(ready)
        # A check time after the clock keeps the timing line out of the compared output.
        self.prs[ready]["commits"]["nodes"][0]["commit"]["status"]["contexts"][-1]["createdAt"] = "2099-01-01T00:00:00Z"
        self.pulls([1, 2])
        self.batch_pr(77, self.base, self.tip)
        return self.prs[ready]["headRefOid"]

    def batch_pr(self, n, base, tip, new=False):
        """The PR of the batch `tip`, whose check has not finished. A `new` one is only opened in this pass."""
        self.prs[n] = self.pr(n, tip)
        self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        self.prs[n]["mergeStateStatus"] = "BLOCKED"
        self.pulls([n])
        row = dict(number=n, state="OPEN", headRefOid=tip, isCrossRepository=False, url="fixture")
        reply = lambda *rows: dict(repository=dict(pullRequests=dict(nodes=list(rows))))
        self.gql("pullRequests(baseRefName:", reply(row),
                 dict(owner="owner", name="repo", base="main", head=f"codex/ci/lit-v1/{base}/{tip}"))
        if new:
            rule = self.rules[-1]
            rule["replies"] = [dict(data=reply()), *[rule.pop("reply")] * 9]
            self.gql("repository(owner:$o,name:$n){id}", dict(repository=dict(id="repo-id")))
            self.gql("draft:$draft", dict(createPullRequest=dict(pullRequest=dict(url="fixture"))))
        else:
            self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/{n}", reply={}))

    def rebatched(self, base, *members, n=79):
        """The batch, PR `n`, that lit cuts from `members` once main is at `base`."""
        repo = Repo(self.remote)
        changes = [dict(number=n, head=head, author="dev") for n, head in members]
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            tip, _ = Engine(repo, self.root / f"again-{n}").batch(
                base, verified_changes(repo, dict(base=base, changes=changes)), lambda _: "model")
        self.batch_pr(n, base, tip, new=True)
        if len(members) == 1:
            self.pulls([members[0][0]])
        return tip

    def overtaken(self):
        """Runs a pass and says where main is and what the records hold. None when nothing changed."""
        before = git(self.remote, "show-ref")
        # Last: the binary asks this in the same query as the batch PR itself.
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        if git(remote, "show-ref") == before:
            self.assertEqual(self.mutations(side), [])
            return None
        lanes = git(remote, "for-each-ref", "--format=%(refname)", "refs/heads/lit/active", "refs/heads/lit/parallel")
        records = [json.loads(git(remote, "show", "-s", "--format=%B", lane)) for lane in lanes.splitlines()]
        return git(remote, "rev-parse", "refs/heads/main"), *records

    LEFT = "2023-11-14T22:00:00Z"  # 800 seconds ago, so 26 PR-minutes of a batch of two are at stake

    def test_a_proven_pr_waits_behind_a_batch_of_two_while_its_checks_move(self):
        # Landing #3 would start both over, for one PR that lands a round sooner.
        self.flight_of_two(started=self.LEFT)
        self.air(self.tip, self.PENDING)
        self.assertIsNone(self.overtaken())
        # However long that takes: a job of its run ended a few minutes ago.
        self.aloft("2023-11-14T20:00:00Z")
        self.rules = [rule for rule in self.rules if "AirGuard" not in rule.get("query_contains", "") and "/jobs?" not in rule["path"]]
        self.air(self.tip, ("trusted", "pending", "2023-11-14T20:01:00Z", None),
                 jobs=[("unit", "success", "2023-11-14T20:01:00Z", "2023-11-14T22:03:00Z"),
                       ("browser", "in_progress", "2023-11-14T20:01:00Z", None)])
        self.assertIsNone(self.overtaken())

    def test_a_proven_pr_passes_a_batch_of_two_that_has_only_just_left(self):
        three = self.flight_of_two()
        again = self.rebatched(three, *self.members)
        self.air(self.tip, ("unit", "QUEUED", WHEN, None), ("deploy", "SKIPPED", WHEN, WHEN))
        main, record = self.overtaken()
        self.assertEqual((main, record["base"], record["tip"]), (three, three, again))
        self.assertEqual((record["members"], record["remaining"]), (self.members, []))
        self.assertIs(record["retry_after_overtake"], True)

    def test_a_proven_pr_passes_a_batch_of_two_that_shows_no_sign_of_life_for_an_hour(self):
        three = self.flight_of_two(started="2023-11-14T20:00:00Z")
        self.rebatched(three, *self.members)
        self.air(self.tip, ("trusted", "pending", "2023-11-14T20:01:00Z", None),
                 jobs=[("unit", "success", "2023-11-14T20:01:00Z", "2023-11-14T21:13:20Z"),
                       ("browser", "in_progress", "2023-11-14T20:01:00Z", None),
                       ("windows", "queued", "2023-11-14T22:13:00Z", None)])
        self.assertEqual(self.overtaken()[0], three)

    def test_a_batch_with_a_failed_check_holds_no_proven_pr_and_is_tested_apart(self):
        # A job of the run behind the batch's pending status has failed, so the batch will not land.
        three = self.flight_of_two(started=self.LEFT)
        one, two = self.members
        halves = self.rebatched(three, one), self.rebatched(three, two, n=80)
        self.air(self.tip, self.PENDING, jobs=[("unit", "failure", WHEN, WHEN), ("browser", "in_progress", WHEN, None)])
        self.air(three, ("full", "success", WHEN, None), run=124)
        main, first, second = self.overtaken()
        self.assertEqual((main, first["base"], second["base"]), (three, three, three))
        # Not together again: that batch would fail the same way. Each half flies in a lane of its own.
        self.assertEqual((first["tip"], second["tip"]), halves)
        self.assertEqual((first["members"], second["members"]), ([one], [two]))
        self.assertIs(first["isolating"], True)
        self.assertNotIn("retry_after_overtake", first)

    def test_a_job_that_is_red_on_the_proven_pr_as_well_ends_no_wait(self):
        three = self.flight_of_two(started=self.LEFT)
        self.air(self.tip, self.PENDING, jobs=[("nightly", "failure", WHEN, WHEN)])
        self.air(three, ("full", "success", WHEN, None), jobs=[("nightly", "failure", WHEN, WHEN)], run=124)
        self.assertIsNone(self.overtaken())

    def test_a_red_check_that_nothing_requires_ends_no_wait(self):
        # The batch lands all the same, so landing #3 now would throw its tests away.
        self.flight_of_two(started=self.LEFT)
        self.air(self.tip, self.PENDING, ("title", "FAILURE", WHEN, WHEN), ("coverage", "failure", WHEN, None))
        self.assertIsNone(self.overtaken())

    def silent_for_73_minutes(self, began):
        """Nothing began or ended on the batch for that long. The test that runs there passed for #3 at 22:10,
        where it `began` at that time."""
        three = self.flight_of_two(started="2023-11-14T21:00:00Z")
        started = ("trusted", "pending", "2023-11-14T21:00:20Z", None)
        self.air(self.tip, started, jobs=[("suite", "in_progress", "2023-11-14T21:00:20Z", None)])
        self.air(three, ("full", "success", WHEN, None), run=124,
                 jobs=[("suite", "success", f"2023-11-14T{began}:00Z", "2023-11-14T22:10:00Z")])
        return three

    def test_a_long_test_that_runs_is_not_taken_for_a_stalled_one(self):
        self.silent_for_73_minutes("21:20")
        self.assertIsNone(self.overtaken())

    def test_a_test_that_runs_for_twice_its_time_is_taken_for_a_stalled_one(self):
        three = self.silent_for_73_minutes("21:40")
        again = self.rebatched(three, *self.members)
        main, record = self.overtaken()
        self.assertEqual((main, record["tip"]), (three, again))

    def checked_batch(self, merge, *checks, state="SUCCESS", full=None, started=WHEN, **more):
        """The batch of #1 and #2, whose own check is `state`. GitHub calls it `merge` for its other `checks`."""
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        git(self.remote, "update-ref", "refs/heads/" + self.branch, self.tip)
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=started,
                       direct="#1 has no full status"))
        self.batch_pr(77, self.base, self.tip)
        self.prs[77]["mergeStateStatus"] = merge
        posted = self.prs[77]["commits"]["nodes"][0]["commit"]["status"]["contexts"]
        if state:
            posted[0]["state"] = state
            checks = ("trusted", state.lower(), started, None), *checks
        else:
            posted.clear()
        if full:
            self.full_suite(77, full)
        self.pulls([1, 2])
        self.air(self.tip, *checks, **more)

    def judged(self, *options):
        """Runs a pass over it."""
        # Last: the binary asks the first one in the same query as the batch PR itself.
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest={}), dict(pr="pr77", head=self.tip))
        return self.parity(*options, "drain", "--no-wait")

    TITLE = ("title", "FAILURE", WHEN, WHEN)

    def test_a_batch_lands_although_a_check_that_nothing_requires_failed(self):
        # GitHub calls it UNSTABLE, and would merge it.
        self.checked_batch("UNSTABLE", self.TITLE, full="SUCCESS")
        side = self.judged("--direct-context", "full")
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/main"), self.tip)
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def test_a_batch_enters_the_queue_although_a_check_that_nothing_requires_failed(self):
        for options in ((), ("--direct-context", "full")):
            with self.subTest(options=options):
                self.rules.clear()
                self.checked_batch("UNSTABLE", self.TITLE)
                side = self.judged(*options)
                self.assertIn("enqueuePullRequest", json.dumps(self.mutations(side)))

    def test_a_batch_waits_for_what_may_bring_its_full_status_but_not_for_ever(self):
        self.checked_batch("UNSTABLE", ("suites", "IN_PROGRESS", WHEN, None))
        side = self.judged("--direct-context", "full")
        self.assertEqual(self.mutations(side), [])
        # The status is there, but its run still works on it, also after an hour.
        begun = "2023-11-14T21:00:00Z"
        for started, job in (WHEN, ("suites", "in_progress", WHEN, None)), (begun, ("suites", "in_progress", begun, None)):
            self.rules.clear()
            self.checked_batch("UNSTABLE", ("full", "pending", started, None), full="PENDING", started=started, jobs=[job])
            side = self.judged("--direct-context", "full")
            self.assertEqual(self.mutations(side), [])
        # That run was cancelled, so nobody will answer.
        self.rules.clear()
        self.checked_batch("UNSTABLE", ("full", "pending", begun, None), full="PENDING", started=begun,
                           jobs=[("suites", "cancelled", begun, begun)])
        side = self.judged("--direct-context", "full")
        self.assertIn("enqueuePullRequest", json.dumps(self.mutations(side)))
        # Nothing began or ended for an hour.
        self.rules.clear()
        long_ago = "2023-11-14T21:13:20Z"
        self.checked_batch("UNSTABLE", ("suites", "IN_PROGRESS", long_ago, None), started=long_ago)
        side = self.judged("--direct-context", "full")
        self.assertIn("enqueuePullRequest", json.dumps(self.mutations(side)))

    def apart(self, *options, run=123):
        """The batch of #1 and #2 is tested apart, on the main it had. What failed is in `run`."""
        one, two = self.members
        self.get("actions/runs?event=merge_group&per_page=100", dict(workflow_runs=[]))
        self.get(f"actions/runs/{run}/artifacts?per_page=100&page=1", dict(artifacts=[]))
        halves = self.rebatched(self.base, one), self.rebatched(self.base, two, n=80)
        side = self.judged(*options)
        remote = side / "intake-remote.git"
        records = [json.loads(git(remote, "show", "-s", "--format=%B", f"refs/heads/lit/{lane}/main"))
                   for lane in ("active", "parallel")]
        self.assertEqual([r["tip"] for r in records], list(halves))
        self.assertEqual([r["members"] for r in records], [[one], [two]])

    def test_a_batch_that_failed_another_required_check_is_tested_apart(self):
        # No wait mends that, however long its own check still runs.
        for own in ("PENDING", "SUCCESS"):
            with self.subTest(own=own):
                self.rules.clear()
                self.checked_batch("BLOCKED", ("lint", "FAILURE", WHEN, WHEN), state=own, required=("trusted", "lint"))
                self.apart()

    def test_a_batch_that_failed_the_full_suite_is_tested_apart(self):
        self.checked_batch("UNSTABLE", full="FAILURE")
        self.apart("--direct-context", "full", run=124)

    def test_a_blocked_batch_waits_whatever_failed_that_nothing_requires(self):
        self.checked_batch("BLOCKED", ("lint", "FAILURE", WHEN, WHEN), required=("trusted", "review"))
        self.assertEqual(self.mutations(self.judged()), [])

    LONG_AGO = "2023-11-14T21:10:00Z"

    def forsaken(self, *checks, home=None, **more):
        """The batch of #1 and #2 left 63 minutes ago, and nothing has begun or ended since. The run that posted
        its status was cancelled. The one that did for #1 ran for the commit `home`."""
        self.rules.clear()
        ended = ("unit", "cancelled", self.LONG_AGO, self.LONG_AGO)
        self.checked_batch("BLOCKED", *checks, **{"state": "PENDING", "started": self.LONG_AGO, "jobs": [ended], **more})
        self.pulls([1])
        self.get("actions/runs/123", dict(head_sha=home or self.members[0][1]))

    def again(self, *groups, **fields):
        """It is tested again, now on the main of today, `groups` one by one."""
        batches = [self.rebatched(self.moved, *group, n=79 + i) for i, group in enumerate(groups)]
        side = self.judged()
        self.assertIn(dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", body=dict(state="closed")), self.mutations(side))
        records = [json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", ref.split()[0])) for ref in
                   self.refs(side, "refs/heads/lit/active").splitlines()]
        self.assertEqual([(r["tip"], r["members"]) for r in records], [(batches[0], [list(m) for m in groups[0]])])
        for name, value in fields.items():
            self.assertEqual(records[0].get(name), value, name)

    def test_a_batch_that_nobody_tests_any_more_is_tested_again(self):
        self.moved = self.advance_main()
        # Its run was cancelled, so its status stays pending. Another run never got a job.
        self.forsaken(runs=[("completed", []), ("queued", [])])
        self.again(self.members, silent=1, remaining=[])
        # Lit's own check has passed, but another one that main requires was cancelled.
        self.forsaken(("lint", "CANCELLED", self.LONG_AGO, self.LONG_AGO), state="SUCCESS", required=("trusted", "lint"))
        self.again(self.members, silent=1)
        # Nobody ever posted its status.
        self.forsaken(state=None)
        self.again(self.members, silent=1)
        # The tests run from outside, so no run would show. None takes this long.
        self.forsaken(state=None, home=self.base, started="2023-11-14T15:43:00Z")
        self.again(self.members, silent=1)

    def test_a_suspect_group_that_nobody_tests_any_more_stays_one(self):
        self.moved = self.advance_main()
        self.forsaken()
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=self.LONG_AGO,
                       isolating=True, silent=0))
        self.again(self.members, silent=1, isolating=True)

    def test_a_batch_is_not_given_up_while_something_may_still_happen_to_it(self):
        ended = ("unit", "cancelled", self.LONG_AGO, self.LONG_AGO)
        away = ("license/cla", "pending", self.LONG_AGO, None)
        twice = [("lint", end, self.LONG_AGO, self.LONG_AGO) for end in ("CANCELLED", "SUCCESS")]
        for why, (checks, case) in dict(
                a_job_runs=([], dict(jobs=[ended, ("browser", "in_progress", self.LONG_AGO, None)])),
                a_job_that_is_not_shown_may_run=([], dict(unseen=1)),
                another_run_does=([], dict(runs=[("in_progress", ["completed", "queued"])])),
                a_run_waits_for_its_turn=([], dict(runs=[("pending", [])])),
                a_run_from_outside_may_still_test_it=([], dict(state=None, home=self.base)),
                it_only_needs_a_person=([], dict(state="SUCCESS")),
                it_needs_another_service=([away], dict(state="SUCCESS", required=("trusted", "license/cla"))),
                it_passed_the_second_time=(twice, dict(state="SUCCESS", required=("trusted", "lint"))),
                one_ended_lately=([], dict(jobs=[ended, ("browser", "success", self.LONG_AGO, WHEN)])),
                it_left_lately=([], dict(started="2023-11-14T21:14:00Z"))).items():
            with self.subTest(why):
                self.forsaken(*checks, **case)
                self.assertEqual(self.mutations(self.judged()), [])
        # The one before it had the same fate, so this time it takes two hours.
        self.forsaken()
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=self.LONG_AGO, silent=1))
        self.assertEqual(self.mutations(self.judged()), [])

    def test_a_pr_that_fails_another_required_check_alone_goes_back_with_its_name(self):
        one = self.members[0]
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            repo = Repo(self.remote)
            alone, _ = Engine(repo, self.root / "alone").batch(
                self.base, verified_changes(repo, dict(base=self.base, changes=[dict(number=1, head=one[1], author="dev")])),
                lambda _: "model")
        git(self.remote, "update-ref", "refs/heads/lit/ready/1", one[1])
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{self.base}/{alone}", alone)
        self.lock(dict(base=self.base, tip=alone, members=[one], remaining=[], started=WHEN), parent=alone)
        self.batch_pr(77, self.base, alone)
        self.pulls([1])
        self.air(alone, self.PENDING, ("lint", "failure", WHEN, None), required=("trusted", "lint"))
        self.get("actions/runs?event=merge_group&per_page=100", dict(workflow_runs=[]))
        self.get("actions/runs/123/artifacts?per_page=100&page=1", dict(artifacts=[]))
        self.returned(1)
        side = self.judged()
        self.assertIn("Failed check: `lint`", json.dumps(self.mutations(side)))
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), f"refs/heads/lit/rejected/1 {one[1]}")

    def check_proven_pr_overtakes(self, queued, expired=False):
        # #1 flies alone and is still checking. #2 was brought up to date with main and passed its
        # full suite there: its head is the exact tree that would land, so it need not wait.
        one, two = self.members
        repo = Repo(self.remote)
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            first, _ = Engine(repo, self.root / "first").batch(
                self.base, verified_changes(repo, dict(base=self.base, changes=[dict(number=1, head=one[1], author="dev")])),
                lambda _: "model")
            again, _ = Engine(repo, self.root / "again").batch(
                two[1], verified_changes(repo, dict(base=two[1], changes=[dict(number=1, head=one[1], author="dev")])),
                lambda _: "model")
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{self.base}/{first}", first)
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        active = dict(base=self.base, tip=first, members=[one], remaining=[], started=WHEN,
                      direct="#1's full is PENDING")
        if expired:
            # Exactly one hour before the fixture clock (EPOCH).
            active.update(retry_after_overtake=True, started="2023-11-14T21:13:20Z")
        self.lock(active, parent=first)
        self.full_suite(2)
        # A check time after the clock keeps the timing line out of the compared output.
        self.prs[2]["commits"]["nodes"][0]["commit"]["status"]["contexts"][-1]["createdAt"] = "2099-01-01T00:00:00Z"
        for n, tip in ((77, first), (79, again)):
            self.prs[n] = self.pr(n, tip)
            self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
            self.prs[n]["mergeStateStatus"] = "BLOCKED"
        # One PR gains a round and one loses one, also while its check runs.
        self.air(first, ("trusted", "pending", "2023-11-14T21:13:20Z", None),
                 jobs=[("suite", "in_progress", "2023-11-14T21:13:20Z", None)])
        if queued:
            self.prs[77].update(isInMergeQueue=True, mergeQueueEntry=dict(position=1, headCommit=None))
        for numbers in ([1], [2], [77], [79]):
            self.pulls(numbers)
        for n, base, tip in ((77, self.base, first), (79, two[1], again)):
            pr = dict(number=n, state="OPEN", headRefOid=tip, isCrossRepository=False, url="fixture")
            self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[pr]))),
                     dict(owner="owner", name="repo", base="main", head=f"codex/ci/lit-v1/{base}/{tip}"))
        prior = self.rules[-1]
        prior["replies"] = [dict(data=dict(repository=dict(pullRequests=dict(nodes=[])))), prior.pop("reply")]
        self.gql("repository(owner:$o,name:$n){id}", dict(repository=dict(id="repo-id")))
        self.gql("draft:$draft", dict(createPullRequest=dict(pullRequest=dict(url="fixture"))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", reply={}))
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), two[1])
        self.assertEqual(self.refs(side, "refs/heads/lit/ready"), f"refs/heads/lit/ready/1 {one[1]}")
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual((record["base"], record["tip"], record["members"]), (two[1], again, [one]))
        self.assertIn("/pulls/77", json.dumps([m for m in self.mutations(side) if m.get("method") == "PATCH"]))
        self.assertIs(record["retry_after_overtake"], True)

        # Start another coordinator with only the remote state. A new full pass on
        # the new main must not cancel the same source's replacement wrapper.
        git(self.remote, "fetch", "-q", "--prune", str(remote), "+refs/heads/*:refs/heads/*")
        three = self.extra_pr(3, parent=two[1])
        git(self.remote, "update-ref", "refs/heads/lit/ready/3", three[1])
        self.full_suite(3)
        self.pulls([3])
        self.air(again, self.PENDING)
        prior["reply"] = prior.pop("replies")[-1]
        before = git(self.remote, "show-ref")
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        self.assertEqual(git(side / "intake-remote.git", "show-ref"), before)
        self.assertEqual(self.mutations(side), [])

        # The waiter withdraws. As soon as the retry passes, it can land and
        # release its reservation without waiting for any timer.
        git(self.remote, "update-ref", "-d", "refs/heads/lit/ready/3")
        self.prs[79]["mergeStateStatus"] = "CLEAN"
        self.prs[79]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "SUCCESS"
        self.full_suite(79)
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/main"), again)
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def overtake_flight(self, aboard, age, overtaken, **record):
        """A batch of `aboard` that started `age` seconds ago and is still checking, while #2 has passed
        its full suite on main's tip."""
        heads = dict(self.members)
        heads.update(self.extra_pr(n) for n in aboard if n not in heads)
        members = [[n, heads[n]] for n in aboard]
        started = datetime.fromtimestamp(int(EPOCH) - age, timezone.utc).isoformat()
        repo = Repo(self.remote)

        def cut(base, name):
            snapshot = dict(base=base, changes=[dict(number=n, head=h, author="dev") for n, h in members])
            with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
                return Engine(repo, self.root / name).batch(base, verified_changes(repo, snapshot), lambda _: "model")[0]

        first = cut(self.base, "first")
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{self.base}/{first}", first)
        for n in {*aboard, 2}:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", heads[n])
        self.lock(dict(base=self.base, tip=first, members=members, remaining=[], started=started,
                       direct="not an exact landing", **record), parent=first)
        self.full_suite(2)
        # A check time after the clock keeps the timing line out of the compared output.
        self.prs[2]["commits"]["nodes"][0]["commit"]["status"]["contexts"][-1]["createdAt"] = "2099-01-01T00:00:00Z"
        batches = [(77, self.base, first)]
        if overtaken and aboard != [2]:
            batches.append((79, heads[2], cut(heads[2], "again")))
        for n, _, tip in batches:
            self.prs[n] = self.pr(n, tip)
            self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
            self.prs[n]["mergeStateStatus"] = "BLOCKED"
        self.pulls(sorted(aboard))
        for n in {2, *(n for n, _, _ in batches)}:
            self.pulls([n])
        for n, base, tip in batches:
            row = dict(number=n, state="OPEN", headRefOid=tip, isCrossRepository=False, url="fixture")
            self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[row]))),
                     dict(owner="owner", name="repo", base="main", head=f"codex/ci/lit-v1/{base}/{tip}"))
        if len(batches) > 1:
            prior = self.rules[-1]
            prior["replies"] = [dict(data=dict(repository=dict(pullRequests=dict(nodes=[])))), prior.pop("reply")]
            self.gql("repository(owner:$o,name:$n){id}", dict(repository=dict(id="repo-id")))
            self.gql("draft:$draft", dict(createPullRequest=dict(pullRequest=dict(url="fixture"))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", reply={}))
        # Its test began when it left, still runs and shows nothing since.
        begun = datetime.fromtimestamp(int(EPOCH) - age, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        self.air(first, ("trusted", "pending", begun, None), jobs=[("suite", "in_progress", begun, None)])
        self.air(heads[2], ("full", "success", WHEN, None), run=124)
        before = git(self.remote, "show-ref")
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        if overtaken:
            self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), heads[2])
        else:
            self.assertEqual(git(remote, "show-ref"), before)
            self.assertEqual(self.mutations(side), [])

    def test_a_proven_pr_leaves_a_nearly_done_batch_of_seven_alone(self):
        self.overtake_flight([1, 3, 4, 5, 6, 7, 8], age=24 * 60, overtaken=False)

    def test_a_proven_pr_overtakes_a_batch_of_seven_that_just_started(self):
        self.overtake_flight([1, 3, 4, 5, 6, 7, 8], age=0, overtaken=True)

    def test_a_proven_pr_overtakes_one_other_pr_after_fifteen_minutes(self):
        self.overtake_flight([1], age=15 * 60, overtaken=True)

    def test_a_proven_pr_waits_for_one_other_pr_that_has_flown_twenty_five_minutes(self):
        self.overtake_flight([1], age=25 * 60, overtaken=False)

    def test_the_loss_limit_holds_to_the_last_second_of_a_batchs_first_hour(self):
        self.overtake_flight([1], age=3599, overtaken=False)

    def test_a_batch_an_hour_old_is_stuck_and_is_overtaken(self):
        self.overtake_flight([1], age=3600, overtaken=True)

    def test_a_proven_pr_alone_aboard_lands_however_long_it_flew_once_the_retry_hold_expires(self):
        self.overtake_flight([2], age=3600, overtaken=True, retry_after_overtake=True)

    def test_a_proven_pr_aboard_a_batch_of_two_lands_alone_and_the_other_flies_again(self):
        # An exact landing never takes two PRs, so #2's proof on main's tip lands #2 now.
        one, two = self.members
        repo = Repo(self.remote)
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            again, _ = Engine(repo, self.root / "again").batch(
                two[1], verified_changes(repo, dict(base=two[1], changes=[dict(number=1, head=one[1], author="dev")])),
                lambda _: "model")
        git(self.remote, "update-ref", "refs/heads/" + self.branch, self.tip)
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN,
                       direct="2 PRs aboard: an exact landing takes one PR whose full ran on the tree that lands"))
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.full_suite(2)
        self.prs[2]["commits"]["nodes"][0]["commit"]["status"]["contexts"][-1]["createdAt"] = "2099-01-01T00:00:00Z"
        self.prs[79] = self.pr(79, again)
        for n in (77, 79):
            self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
            self.prs[n]["mergeStateStatus"] = "BLOCKED"
        for numbers in ([1, 2], [1], [77], [79]):
            self.pulls(numbers)
        for n, base, tip in ((77, self.base, self.tip), (79, two[1], again)):
            pr = dict(number=n, state="OPEN", headRefOid=tip, isCrossRepository=False, url="fixture")
            self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[pr]))),
                     dict(owner="owner", name="repo", base="main", head=f"codex/ci/lit-v1/{base}/{tip}"))
        prior = self.rules[-1]
        prior["replies"] = [dict(data=dict(repository=dict(pullRequests=dict(nodes=[])))), prior.pop("reply")]
        self.gql("repository(owner:$o,name:$n){id}", dict(repository=dict(id="repo-id")))
        self.gql("draft:$draft", dict(createPullRequest=dict(pullRequest=dict(url="fixture"))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", reply={}))
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), two[1])
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual((record["base"], record["tip"], record["members"]), (two[1], again, [one]))
        self.assertIs(record["retry_after_overtake"], True)

    def test_a_lone_pr_whose_check_failed_is_overtaken_and_then_tested_by_itself(self):
        # With the others it would fail their batch.
        one, two = self.members
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            repo = Repo(self.remote)
            first, _ = Engine(repo, self.root / "first").batch(
                self.base, verified_changes(repo, dict(base=self.base, changes=[dict(number=1, head=one[1], author="dev")])),
                lambda _: "model")
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{self.base}/{first}", first)
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.lock(dict(base=self.base, tip=first, members=[one], remaining=[], started=WHEN,
                       direct="#1's full is PENDING"), parent=first)
        self.full_suite(2)
        self.prs[2]["commits"]["nodes"][0]["commit"]["status"]["contexts"][-1]["createdAt"] = "2099-01-01T00:00:00Z"
        self.pulls([2])
        self.batch_pr(77, self.base, first)
        again = self.rebatched(two[1], one)
        self.air(first, self.PENDING, jobs=[("unit", "failure", WHEN, WHEN), ("browser", "in_progress", WHEN, None)])
        self.air(two[1], ("full", "success", WHEN, None), run=124)
        main, record = self.overtaken()
        self.assertEqual((main, record["tip"], record["members"]), (two[1], again, [one]))
        self.assertIs(record["isolating"], True)

    def test_a_proven_pr_lands_alone_before_a_new_batch_is_cut(self):
        one, two = self.members
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.full_suite(1)
        self.prs[1]["commits"]["nodes"][0]["commit"]["status"]["contexts"][-1]["createdAt"] = "2099-01-01T00:00:00Z"
        self.prs[2]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        self.prs[2]["mergeStateStatus"] = "BLOCKED"
        self.pulls([1, 2])
        self.pulls([2])
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), one[1])
        self.assertEqual(self.refs(side, "refs/heads/lit"), f"refs/heads/lit/ready/2 {two[1]}")

    def test_a_pr_without_main_s_tip_waits_for_the_batch_in_flight(self):
        moved = self.advance_main()
        one, two = self.members
        repo = Repo(self.remote)
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            first, _ = Engine(repo, self.root / "first").batch(
                moved, verified_changes(repo, dict(base=moved, changes=[dict(number=1, head=one[1], author="dev")])),
                lambda _: "model")
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{moved}/{first}", first)
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.lock(dict(base=moved, tip=first, members=[one], remaining=[], started=WHEN,
                       direct="#1's full is PENDING"), parent=first)
        self.full_suite(2)
        self.prs[77] = self.pr(77, first)
        self.prs[77]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        self.prs[77]["mergeStateStatus"] = "BLOCKED"
        for numbers in ([1], [2], [77]):
            self.pulls(numbers)
        pr = dict(number=77, state="OPEN", headRefOid=first, isCrossRepository=False, url="fixture")
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[pr]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "drain", "--no-wait")
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/main"), moved)
        self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 2)
        self.assertEqual(self.mutations(side), [])

    def test_a_drift_option_other_than_files_or_none_is_refused(self):
        run = lit(self.root, {}, "intake", REPO, "--context", CONTEXT, "--direct-drift", "some", "drain")
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("--direct-drift", run.stderr)

    def test_freshen_brings_a_labelled_pr_still_checking_up_to_date_and_leaves_a_red_one(self):
        moved = self.advance_main()
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n, _ in self.members])
        for n, state in ((1, "PENDING"), (2, "FAILURE")):
            self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = state
            self.prs[n]["mergeStateStatus"] = "BLOCKED"
        self.pulls([1, 2])
        self.rules.append(dict(method="PUT", path=f"/repos/{REPO}/pulls/1/update-branch",
                               reply=dict(message="Updating pull request branch.")))
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "tick", "--freshen")
        puts = [m for m in self.mutations(side) if m.get("method") == "PUT"]
        self.assertEqual(len(puts), 1, self.mutations(side))
        self.assertIn("/pulls/1/update-branch", json.dumps(puts[0]))
        self.assertIn(self.members[0][1], json.dumps(puts[0]))
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/main"), moved)

    def behind(self, labelled, *, check="PENDING"):
        """The labelled PRs, each behind main with its check at `check`, and an update rule for each."""
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n in labelled])
        for n in labelled:
            self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = check
            self.prs[n]["mergeStateStatus"] = "BLOCKED"
            self.rules.append(dict(method="PUT", path=f"/repos/{REPO}/pulls/{n}/update-branch", reply={}))

    def updates(self, *args):
        side = self.parity(*args, "tick", "--freshen")
        return [int(m["path"].split("/")[-2]) for m in self.mutations(side) if m.get("method") == "PUT"]

    EXACT = ("--direct-context", "full", "--direct-drift", "none")

    def test_freshen_updates_a_lone_waiting_pr_when_only_one_can_land(self):
        self.advance_main()
        self.behind([1])
        self.pulls([1])
        self.assertEqual(self.updates(*self.EXACT), [1])

    def test_freshen_leaves_two_waiting_prs_that_would_share_a_batch(self):
        self.advance_main()
        self.behind([1, 2])
        self.pulls([1, 2])
        self.assertEqual(self.updates(*self.EXACT), [])
        # Under the file rule both can land, so both are updated as before.
        self.assertEqual(self.updates("--direct-context", "full"), [1, 2])

    def test_freshen_counts_a_green_pr_as_company(self):
        self.advance_main()
        self.behind([1, 2])
        # Green but not ready, so the tick cuts no batch from it.
        self.prs[2]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "SUCCESS"
        self.pulls([1, 2])
        self.assertEqual(self.updates(*self.EXACT), [])

    def test_freshen_counts_a_pinned_pr_as_company(self):
        self.advance_main()
        self.behind([1, 2])
        git(self.remote, "update-ref", "refs/heads/lit/ready/2", self.members[1][1])
        self.pulls([1, 2])
        self.pulls([2])
        self.assertEqual(self.updates(*self.EXACT), [])

    def test_freshen_does_not_count_a_pr_in_conflict_as_company(self):
        self.advance_main()
        self.behind([1, 2])
        self.prs[2]["mergeStateStatus"] = "DIRTY"
        self.pulls([1, 2])
        self.assertEqual(self.updates(*self.EXACT), [1])

    def test_freshen_does_not_count_a_pr_sent_back_at_its_head(self):
        self.advance_main()
        self.behind([1, 2])
        git(self.remote, "update-ref", "refs/heads/lit/rejected/2", self.members[1][1])
        self.pulls([1, 2])
        self.assertEqual(self.updates(*self.EXACT), [1])

    def test_freshen_leaves_a_lone_pr_while_a_batch_is_in_the_air(self):
        moved = self.advance_main()
        one, two = self.members
        repo = Repo(self.remote)
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            first, _ = Engine(repo, self.root / "first").batch(
                moved, verified_changes(repo, dict(base=moved, changes=[dict(number=1, head=one[1], author="dev")])),
                lambda _: "model")
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{moved}/{first}", first)
        git(self.remote, "update-ref", "refs/heads/lit/ready/1", one[1])
        self.lock(dict(base=moved, tip=first, members=[one], remaining=[], started=WHEN,
                       direct="#1's full is PENDING"), parent=first)
        self.behind([2])
        self.prs[77] = self.pr(77, first)
        self.prs[77]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        self.prs[77]["mergeStateStatus"] = "BLOCKED"
        for numbers in ([1], [2], [77]):
            self.pulls(numbers)
        row = dict(number=77, state="OPEN", headRefOid=first, isCrossRepository=False, url="fixture")
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[row]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.assertEqual(self.updates(*self.EXACT), [])

    def test_freshen_does_not_ask_github_to_update_a_pr_that_conflicts_with_main(self):
        self.advance_main()
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=1, pull_request={})])
        self.prs[1]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        self.prs[1]["mergeStateStatus"] = "DIRTY"
        self.pulls([1])
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "tick", "--freshen")
        self.assertFalse([m for m in self.mutations(side) if m.get("method") == "PUT"], self.mutations(side))

    def test_freshen_leaves_a_pr_that_already_has_main(self):
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=1, pull_request={})])
        self.prs[1]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        self.prs[1]["mergeStateStatus"] = "BLOCKED"
        self.pulls([1])
        side = self.parity("tick", "--freshen")
        self.assertFalse([m for m in self.mutations(side) if m.get("method") == "PUT"])

    def test_freshen_distinguishes_a_stale_head_from_a_merge_containing_main(self):
        main = self.advance_main()
        # #2 picked up main through its second parent, #1 is still behind.
        old = self.members[1][1]
        tree = git(self.remote, "merge-tree", "--write-tree", old, main)
        merged = git(self.remote, "commit-tree", tree, "-p", old, "-p", main, "-m", "update #2")
        git(self.remote, "update-ref", "refs/pull/2/head", merged)
        self.prs[2] = self.pr(2, merged)
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n in (1, 2)])
        for n in (1, 2):
            self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
            self.prs[n]["mergeStateStatus"] = "BLOCKED"
        self.pulls([1, 2])
        self.rules.append(dict(method="PUT", path=f"/repos/{REPO}/pulls/1/update-branch", reply={}))
        side = self.parity("tick", "--freshen")
        updates = [m["path"] for m in self.mutations(side) if m.get("method") == "PUT"]
        self.assertEqual(updates, [f"/repos/{REPO}/pulls/1/update-branch"])

    def updated_head_behind_main_again(self, started):
        """#2's head merged main's first tip; main then moved a second time, so #2 is behind again.
        #1 is behind with its check running; #2's check is running too, or has not reported yet."""
        first = self.advance_main()
        old = self.members[1][1]
        tree = git(self.remote, "merge-tree", "--write-tree", old, first)
        merged = git(self.remote, "commit-tree", tree, "-p", old, "-p", first, "-m", "update #2")
        git(self.remote, "update-ref", "refs/pull/2/head", merged)
        self.prs[2] = self.pr(2, merged)
        self.advance_main()
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n in (1, 2)])
        for n in (1, 2):
            contexts = self.prs[n]["commits"]["nodes"][0]["commit"]["status"]["contexts"]
            if n == 2 and not started:
                contexts.clear()
            else:
                contexts[0]["state"] = "PENDING"
            self.prs[n]["mergeStateStatus"] = "BLOCKED"
        self.pulls([1, 2])
        for n in (1, 2):
            self.rules.append(dict(method="PUT", path=f"/repos/{REPO}/pulls/{n}/update-branch", reply={}))
        return self.parity("tick", "--freshen")

    def test_freshen_does_not_restart_a_running_check_again_when_the_branch_moves_a_second_time(self):
        side = self.updated_head_behind_main_again(started=True)
        updates = [m["path"] for m in self.mutations(side) if m.get("method") == "PUT"]
        self.assertEqual(updates, [f"/repos/{REPO}/pulls/1/update-branch"])

    def test_freshen_still_updates_an_updated_head_whose_check_has_not_started(self):
        side = self.updated_head_behind_main_again(started=False)
        updates = [m["path"] for m in self.mutations(side) if m.get("method") == "PUT"]
        self.assertEqual(updates, [f"/repos/{REPO}/pulls/1/update-branch", f"/repos/{REPO}/pulls/2/update-branch"])

    def lose_push_reply(self, *args, unreadable=False):
        """Run the real atomic push on both parity remotes, then drop only its reply."""
        with tempfile.TemporaryDirectory() as tmp:
            wrapper, events = Path(tmp) / "git", Path(tmp) / "events"
            wrapper.write_text(r"""#!/bin/sh
case " $* " in
  *" push --atomic "*)
    test "$GIT_ALLOW_PROTOCOL" = file || exit 77
    echo push >> "$PUSH_EVENTS"
    case " $* " in
      *:refs/heads/main" "*)
        "$REAL_GIT" "$@" >/dev/null 2>&1 || exit 70
        echo applied >> "$PUSH_EVENTS"
        echo 'connection lost' >&2
        exit 1 ;;
    esac ;;
  *" ls-remote --refs "*)
    echo read >> "$PUSH_EVENTS"
    if [ "$READ_FAULT" = yes ]; then exit 1; fi ;;
esac
exec "$REAL_GIT" "$@"
""")
            wrapper.chmod(0o755)
            with patch.dict(os.environ, PATH=tmp + os.pathsep + os.environ["PATH"],
                            REAL_GIT=shutil.which("git"), PUSH_EVENTS=str(events),
                            READ_FAULT="yes" if unreadable else "no"):
                side = self.parity("--direct-context", "full", *args, "drain", "--no-wait",
                                   notes=True, expected_exit=1 if unreadable else 0)
            self.assertEqual(events.read_text().splitlines(), ["push", "applied", "read"] * 2)
            self.assertEqual(self.mutations(side), [])
            return side

    @unittest.skipUnless(os.name == "posix", "uses a shell wrapper around local Git")
    def test_lost_batch_reply_does_not_write_a_refusal_or_repeat_landing_notes(self):
        self.pinned_batch()
        self.full_suite(1)
        self.full_suite(2)
        self.pulls([1, 2])
        side = self.lose_push_reply()
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/main"), self.tip)
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    @unittest.skipUnless(os.name == "posix", "uses a shell wrapper around local Git")
    def test_lost_reply_and_failed_confirmation_stop_the_pass_without_replaying(self):
        self.pinned_batch()
        self.full_suite(1)
        self.full_suite(2)
        self.pulls([1, 2])
        side = self.lose_push_reply(unreadable=True)
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/main"), self.tip)
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    @unittest.skipUnless(os.name == "posix", "uses a shell wrapper around local Git")
    def test_lost_singleton_reply_does_not_rebatch_the_already_landed_pr(self):
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.full_suite(1)
        self.prs[2]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        self.prs[2]["mergeStateStatus"] = "BLOCKED"
        self.pulls([1, 2])
        self.pulls([2])
        side = self.lose_push_reply("--direct-drift", "none")
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/main"), self.members[0][1])
        self.assertEqual(self.refs(side, "refs/heads/lit"), f"refs/heads/lit/ready/2 {self.members[1][1]}")

    def test_main_refusing_lit_s_push_sends_the_batch_through_the_queue(self):
        self.pinned_batch()
        self.full_suite(1)
        self.full_suite(2)
        self.pulls([1, 2])
        self.pulls([77])
        hook = self.remote / "hooks" / "pre-receive"
        hook.write_text("#!/bin/sh\nwhile read old new ref; do [ \"$ref\" = refs/heads/main ] && "
                        "{ echo 'protected branch' >&2; exit 1; }; done; exit 0\n")
        hook.chmod(0o755)
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest=dict(mergeQueueEntry=dict(position=1))),
                 dict(pr="pr77", head=self.tip))
        side = self.parity("--direct-context", "full", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        self.assertEqual(git(remote, "rev-parse", "refs/heads/main"), self.base)
        record = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["refused"], "main refused lit's push: protected branch")

    def test_a_failed_required_job_splits_a_still_queued_batch_with_both_pins_intact(self):
        self.failed_batch(early=True)

    def test_a_failed_batch_returns_the_implicated_source_and_rechecks_the_other(self):
        self.failed_batch(early=False)

    def test_a_promoted_flights_failed_group_is_not_blamed_while_it_is_not_built_on_main(self):
        self.failed_batch(early=True, stacked=True)

    def test_a_running_group_with_a_published_receipt_identifies_the_failing_source(self):
        self.failed_batch(early=True, receipt_ready=True)

    def test_a_second_run_with_wider_reads_does_not_erase_the_specific_failure(self):
        self.failed_batch(early=False, second_run=True)

    def failed_batch(self, early, receipt_ready=False, stacked=False, second_run=False):
        from zipfile import ZipFile, ZIP_DEFLATED
        first = git(self.remote, "rev-parse", self.tip + "^1")
        git(self.remote, "update-ref", "refs/heads/" + self.branch, self.tip)
        for n, head in self.members:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        record = dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN)
        if stacked:
            record.update(stacked=True, successor_of=dict(headRefOid=self.base, number=76))
        tree = git(self.remote, "rev-parse", self.tip + "^{tree}")
        lock = git(self.remote, "commit-tree", tree, "-p", self.tip, "-m", json.dumps(record))
        git(self.remote, "update-ref", "refs/heads/lit/active/main", lock)
        if early:
            group = dict(oid=self.tip)
            self.prs[77].update(isInMergeQueue=True, mergeQueueEntry=dict(position=1, state="AWAITING_CHECKS", headCommit=group))
            checks = [dict(name="required", status="COMPLETED", conclusion="FAILURE", isRequired=True,
                           checkSuite=dict(app=dict(slug="github-actions"))),
                      dict(name="slow sibling", status="IN_PROGRESS", isRequired=True)]
            observed = dict(oid=self.tip, statusCheckRollup=dict(contexts=dict(nodes=checks, pageInfo=dict(hasNextPage=False))))
            self.gql("LitQueueChecks", dict(repository=dict(pullRequest=dict(headRefOid=self.tip,
                     mergeQueueEntry=dict(position=1, headCommit=observed)))))
        else:
            self.prs[77]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "FAILURE"
        self.prs[78] = self.pr(78, first)
        self.prs[78]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "PENDING"
        self.pulls([1, 2])
        wrappers = [(77, self.tip), (78, first)]
        if early:
            self.pulls([2])
            n, h = self.members[1]
            repo = Repo(self.remote)
            snapshot = dict(base=self.base, changes=[dict(number=n, head=h, author="dev")])
            with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
                sibling, _ = Engine(repo, self.root / "second").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
            self.prs[79] = dict(self.pr(79, sibling), isInMergeQueue=True)
            wrappers.append((79, sibling))
        for n, head in wrappers:
            self.pulls([n])
            self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
                dict(number=n, state="OPEN", headRefOid=head, isCrossRepository=False, url="fixture")
            ]))), dict(owner="owner", name="repo", base="main", head=f"codex/ci/lit-v1/{self.base}/{head}"))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/77", reply={}))
        zip_path = f"repos/{REPO}/actions/artifacts/211/zip"
        # The batch PR keeps its fast status (run 123); the failing tests' receipts are in its merge-group run.
        run = dict(id=456, head_branch=f"gh-readonly-queue/main/pr-77-{self.base}", head_sha=self.tip if receipt_ready else "group",
                   status="in_progress" if early else "completed", run_attempt=1, created_at=WHEN)
        runs = [run]
        if second_run:
            runs.append(dict(run, id=457))
            other = f"repos/{REPO}/actions/artifacts/212/zip"
            self.get("actions/runs/457/artifacts?per_page=100&page=1", dict(artifacts=[
                dict(name="lit-tests", expired=False, archive_download_url=other)]))
            with ZipFile(self.root / "second.zip", "w", compression=ZIP_DEFLATED) as archive:
                archive.writestr("suite/result.json", json.dumps(dict(job="other", failed_reads={
                    "test_2": dict(tracked=["feature-1", "feature-2"])})))
            self.rules.append(dict(method="GET", path="/" + other, file="second.zip"))
        self.get("actions/runs?event=merge_group&per_page=100", dict(workflow_runs=runs))
        self.get("actions/runs/456/artifacts?per_page=100&page=1", dict(artifacts=[
            dict(name="lit-tests", expired=False, archive_download_url=zip_path)]))
        with ZipFile(self.root / "failed.zip", "w", compression=ZIP_DEFLATED) as archive:
            archive.writestr("suite/result.json", json.dumps(dict(job="suite", failed_reads={
                "test_2": dict(tracked=["feature-2"], absent=[], listings=[])})))
        self.rules.append(dict(method="GET", path="/" + zip_path, file="failed.zip"))
        self.returned(2)
        side = self.parity("--max-batch", "auto", "drain", "--no-wait")
        remote = side / "intake-remote.git"
        if stacked:
            # The group's first parent is not on main, so a failure may be the predecessor's: no blame yet.
            self.assertEqual(self.mutations(side), [])
            self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), "")
            self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 2)
            kept = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
            self.assertNotIn("closing", kept)
            return
        next_batch = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        if early and not receipt_ready:
            self.assertEqual(next_batch["members"], [self.members[0]])
            parallel = json.loads(git(remote, "show", "-s", "--format=%B", "refs/heads/lit/parallel/main"))
            self.assertEqual(parallel["members"], [self.members[1]])
            self.assertTrue(parallel["isolated_sibling"])
            self.assertEqual(len(self.refs(side, "refs/heads/lit/ready").splitlines()), 2)
            self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), "")
            self.assertEqual(git(remote, "rev-parse", "main"), self.base)
            return
        # Blame named #2 and cleared #1 in the same round, so both count as decided.
        self.assertEqual(next_batch["red"], [1.0, 2.0])
        self.assertEqual(next_batch["members"], [self.members[0]])
        self.assertEqual(next_batch["tip"], first)
        self.assertEqual(git(remote, "for-each-ref", "--format=%(refname)", "refs/heads/lit/ready"), "refs/heads/lit/ready/1")
        # The source blame named goes back to its author with the main commit, check and test.
        head2 = self.members[1][1]
        sent = [m for m in self.mutations(side) if m["path"].startswith(f"/repos/{REPO}/issues/2/")]
        check = "`required`" if early else f"`{CONTEXT}`"
        self.assertEqual(sent, [
            dict(method="POST", path=f"/repos/{REPO}/issues/2/comments", body=dict(body=(
                "lit sent this PR back. Batch #77 failed with this PR in it, and lit keeps this head "
                "out of its batches until you push a fix.\n\n"
                f"- Main commit it failed against: `{self.base}`\n"
                f"- This PR's head: `{head2}`\n"
                f"- Failed check: {check}\n"
                "- Failing tests: `test_2`\n\n"
                "Push a fix to this branch and lit takes the PR back on its next pass and removes the "
                "`lit-returned` label.\n"))),
            dict(method="POST", path=f"/repos/{REPO}/issues/2/labels", body=dict(labels=["lit-returned"])),
        ])

    def test_a_pr_that_fails_alone_goes_back_to_its_author_with_its_failing_test(self):
        from zipfile import ZipFile, ZIP_DEFLATED
        n, head = self.members[0]
        repo = Repo(self.remote)
        snapshot = dict(base=self.base, changes=[dict(number=n, head=head, author="dev")])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            solo, _ = Engine(repo, self.root / "solo").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
        git(self.remote, "update-ref", f"refs/heads/codex/ci/lit-v1/{self.base}/{solo}", solo)
        git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        self.lock(dict(base=self.base, tip=solo, members=[[n, head]], remaining=[], started=WHEN), parent=solo)
        self.prs[78] = self.pr(78, solo)
        self.prs[78]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["state"] = "FAILURE"
        self.pulls([n])
        self.pulls([78])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=78, state="OPEN", headRefOid=solo, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        # No merge group ran, so the receipts come from the run behind the red PR status (123).
        self.get("actions/runs?event=merge_group&per_page=100", dict(workflow_runs=[]))
        zip_path = f"repos/{REPO}/actions/artifacts/212/zip"
        self.get("actions/runs/123/artifacts?per_page=100&page=1", dict(artifacts=[
            dict(name="lit-tests", expired=False, archive_download_url=zip_path)]))
        with ZipFile(self.root / "solo.zip", "w", compression=ZIP_DEFLATED) as archive:
            archive.writestr("suite/result.json", json.dumps(dict(job="suite", failed_reads={
                "test_1": dict(tracked=["feature-1"], absent=[], listings=[])})))
        self.rules.append(dict(method="GET", path="/" + zip_path, file="solo.zip"))
        self.returned(n)
        self.rules.append(dict(method="PATCH", path=f"/repos/{REPO}/pulls/78", reply={}))
        side = self.parity("drain", "--no-wait", notes=True)
        self.assertEqual(self.refs(side, "refs/heads/lit/rejected"), f"refs/heads/lit/rejected/{n} {head}")
        comment, label = [m for m in self.mutations(side) if m["path"].startswith(f"/repos/{REPO}/issues/")]
        self.assertEqual(comment["path"], f"/repos/{REPO}/issues/{n}/comments")
        self.assertTrue(comment["body"]["body"].startswith("Go-around: batch #78 could not land with this PR aboard"))
        self.assertIn("Batch #78 failed with this PR in it", comment["body"]["body"])
        self.assertIn(f"- Main commit it failed against: `{self.base}`\n", comment["body"]["body"])
        self.assertIn(f"- Failed check: `{CONTEXT}`\n", comment["body"]["body"])
        self.assertIn("- Failing tests: `test_1`\n", comment["body"]["body"])
        self.assertEqual(label, dict(method="POST", path=f"/repos/{REPO}/issues/{n}/labels",
                                     body=dict(labels=["lit-returned"])))

    def told(self, n):
        """The fixture reply for the note a landed source gets."""
        self.rules.append(dict(method="POST", path=f"/repos/{REPO}/issues/{n}/comments", reply={}))

    def test_a_landed_flight_tells_each_source_who_it_flew_with_and_how_long_it_took(self):
        self.pinned_batch()
        self.lock(dict(base=self.base, tip=self.tip, members=self.members, remaining=[], started=WHEN,
                       source_green_at={"1": WHEN, "2": WHEN}))
        self.full_suite(1)
        self.full_suite(2)
        self.pulls([1, 2])
        self.told(1)
        self.told(2)
        side = self.parity("--direct-context", "full", "drain", "--no-wait", notes=True)
        self.assertEqual(git(side / "intake-remote.git", "rev-parse", "refs/heads/main"), self.tip)
        notes = [m for m in self.mutations(side) if m["path"].endswith("/comments")]
        self.assertEqual([m["path"] for m in notes],
                         [f"/repos/{REPO}/issues/1/comments", f"/repos/{REPO}/issues/2/comments"])
        for note in notes:
            body = note["body"]["body"]
            self.assertIn(" landed on `main` with 1 other PR.", body)
            self.assertTrue(body.endswith("\n\nIntake to landed: 20s.\n"), body)
            self.assertNotIn("#2", body.replace("Batch #", ""))  # the other source is counted, never linked
    def test_a_batch_that_landed_through_the_merge_queue_tells_each_source_once(self):
        self.pinned_batch()
        git(self.remote, "update-ref", "refs/heads/main", self.tip)
        self.pulls([1, 2])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="MERGED", headRefOid=self.tip, isCrossRepository=False, url="fixture",
                 mergedAt="2023-11-14T22:13:20Z")
        ]))))
        self.told(1)
        self.told(2)
        side = self.parity("drain", "--no-wait", notes=True)
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")
        notes = [m for m in self.mutations(side) if m["path"].endswith("/comments")]
        self.assertEqual([m["path"] for m in notes],
                         [f"/repos/{REPO}/issues/1/comments", f"/repos/{REPO}/issues/2/comments"])
        self.assertTrue(all(m["body"]["body"].startswith("Wheels down. Batch #77 landed on `main` with 1 other PR.")
                            for m in notes))

    def test_a_batch_cut_right_after_a_landing_reads_an_unknown_pr_again_and_takes_both(self):
        # Batch #77 has just landed. GitHub does not yet know whether #3 can merge onto the new main.
        self.pinned_batch()
        git(self.remote, "update-ref", "refs/heads/main", self.tip)
        fresh = [self.extra_pr(n) for n in (3, 4)]
        for n, head in fresh:
            git(self.remote, "update-ref", f"refs/heads/lit/ready/{n}", head)
        repo = Repo(self.remote)
        snapshot = dict(base=self.tip, changes=[dict(number=n, head=h, author="dev") for n, h in fresh])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            tip, _ = Engine(repo, self.root / "next").batch(self.tip, verified_changes(repo, snapshot), lambda _: "model")
        self.prs[78] = self.pr(78, tip)
        self.pulls([3, 4])
        rule = self.rules[-1]
        clean = rule.pop("reply")
        unknown = json.loads(json.dumps(clean))
        unknown["data"]["repository"]["p3"]["mergeStateStatus"] = "UNKNOWN"
        rule["replies"] = [unknown] + [clean] * 8
        self.pulls([1, 2])
        self.pulls([78])
        for number, head, state in [(77, self.tip, "MERGED"), (78, tip, "OPEN")]:
            branch = f"codex/ci/lit-v1/{self.base if number == 77 else self.tip}/{head}"
            row = dict(number=number, state=state, headRefOid=head, isCrossRepository=False, url="fixture", mergedAt=WHEN)
            self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[row]))),
                     dict(owner="owner", name="repo", base="main", head=branch))
        prior = self.rules[-1]
        prior["replies"] = [dict(data=dict(repository=dict(pullRequests=dict(nodes=[])))), prior.pop("reply")]
        self.gql("repository(owner:$o,name:$n){id}", dict(repository=dict(id="repo-id")))
        self.gql("draft:$draft", dict(createPullRequest=dict(pullRequest=dict(url="fixture"))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest=dict(mergeQueueEntry=dict(position=1))),
                 dict(pr="pr78", head=tip))
        side = self.parity("drain", "--no-wait")
        record = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["members"], fresh)

    def test_a_tick_holds_a_pr_github_never_settles_on_after_the_bounded_reads(self):
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=1, pull_request={})])
        self.prs[1]["mergeStateStatus"] = "UNKNOWN"
        self.pulls([1])
        side = self.parity("tick")
        self.assertEqual(self.refs(side, "refs/heads/lit"), "")

    def boarding(self, *, green=WHEN, pending="PENDING"):
        """Source 1 is ready; source 2 is still running the required check (or not)."""
        status = self.prs[1]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]
        status["createdAt"] = green
        two = self.prs[2]["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]
        two["state"] = pending
        self.prs[2]["mergeStateStatus"] = "BLOCKED"
        self.get("issues?state=open&labels=lit-ready&sort=created&direction=asc&per_page=100&page=1",
                 [dict(number=n, pull_request={}) for n, _ in self.members])
        self.pulls([1, 2])

    def solo(self):
        """Source 1 alone as a batch: what a cut after the wait enqueues."""
        n, head = self.members[0]
        repo = Repo(self.remote)
        snapshot = dict(base=self.base, changes=[dict(number=n, head=head, author="dev")])
        with patch.dict(os.environ, SOURCE_DATE_EPOCH=EPOCH):
            tip, _ = Engine(repo, self.root / "model1").batch(self.base, verified_changes(repo, snapshot), lambda _: "model")
        self.prs[78] = self.pr(78, tip)
        self.pulls([78])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=78, state="OPEN", headRefOid=tip, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
        self.gql("enqueuePullRequest", dict(enqueuePullRequest=dict(mergeQueueEntry=dict(position=1))),
                 dict(pr="pr78", head=tip))
        return tip

    def test_a_lone_ready_pr_waits_at_the_gate_while_another_is_still_checking(self):
        self.boarding()
        side = self.parity("--boarding-window", "5", "tick")
        # Source 1 stays pinned and no batch was cut; the same sources fly together next pass.
        self.assertEqual(self.refs(side, "refs/heads/lit"), f"refs/heads/lit/ready/1 {self.members[0][1]}")
        self.assertEqual(self.mutations(side), [])

    def pair(self, enqueue=False):
        """The batch of sources 1 and 2, whose own checks passed."""
        self.pulls([77])
        self.gql("pullRequests(baseRefName:", dict(repository=dict(pullRequests=dict(nodes=[
            dict(number=77, state="OPEN", headRefOid=self.tip, isCrossRepository=False, url="fixture")
        ]))))
        self.gql("REMOVED_FROM_MERGE_QUEUE_EVENT", dict(repository=dict(pullRequest=dict(timelineItems=dict(nodes=[])))))
        if enqueue:
            self.gql("mergeQueue(branch:", dict(repository=dict(mergeQueue=dict(entries=dict(nodes=[])))))
            self.gql("enqueuePullRequest", dict(enqueuePullRequest=dict(mergeQueueEntry=dict(position=1))),
                     dict(pr="pr77", head=self.tip))

    def flight(self, side):
        return json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))

    def test_early_boarding_takes_a_pr_whose_check_still_runs_and_waits_for_it_before_landing(self):
        self.boarding()
        self.pair()
        side = self.parity("tick", "--early-boarding")
        record = self.flight(side)
        self.assertEqual((record["members"], record["tip"]), (self.members, self.tip))
        # Only source 1 has a time at which its check passed. Nothing asks GitHub's queue for the batch.
        self.assertEqual(list(record["source_green_at"]), ["1"])
        self.assertEqual(self.mutations(side), [])

    def test_an_early_batch_goes_on_once_every_check_has_passed(self):
        self.boarding(pending="SUCCESS")
        self.prs[2]["mergeStateStatus"] = "CLEAN"
        self.pair(enqueue=True)
        self.parity("tick", "--early-boarding")

    def test_early_boarding_leaves_a_pr_whose_check_failed(self):
        self.boarding(pending="FAILURE")
        tip = self.solo()
        side = self.parity("tick", "--early-boarding")
        self.assertEqual(self.flight(side)["tip"], tip)

    def test_a_pr_whose_own_check_runs_on_the_tree_that_would_land_gets_no_batch(self):
        self.boarding()
        self.rules[0] = dict(self.rules[0], reply=[dict(number=2, pull_request={})])
        self.pulls([2])
        side = self.parity("--direct-context", "full", "--direct-drift", "none", "tick", "--early-boarding")
        self.assertEqual(self.refs(side, "refs/heads/lit"), f"refs/heads/lit/ready/2 {self.members[1][1]}")
        self.assertEqual(self.mutations(side), [])

    def test_the_boarding_window_ends_and_the_lone_pr_leaves(self):
        # Source 1 went green ten minutes before the clock; the window is five.
        self.boarding(green="2023-11-14T22:03:00Z")
        tip = self.solo()
        side = self.parity("--boarding-window", "5", "tick")
        record = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["members"], [self.members[0]])
        self.assertEqual(record["tip"], tip)

    def test_the_boarding_window_is_off_unless_a_host_opts_in(self):
        self.boarding()
        tip = self.solo()
        side = self.parity("tick")
        record = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["tip"], tip)

    def test_a_failed_neighbour_is_not_a_reason_to_wait(self):
        self.boarding(pending="FAILURE")
        tip = self.solo()
        side = self.parity("--boarding-window", "5", "tick")
        record = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["tip"], tip)

    def test_nothing_else_close_cuts_at_once(self):
        self.boarding()
        # Only source 1 carries the label, so no other PR is close.
        self.rules[0] = dict(self.rules[0], reply=[dict(number=1, pull_request={})])
        tip = self.solo()
        side = self.parity("--boarding-window", "5", "tick")
        record = json.loads(git(side / "intake-remote.git", "show", "-s", "--format=%B", "refs/heads/lit/active/main"))
        self.assertEqual(record["tip"], tip)


@unittest.skipUnless(os.environ.get("LIT_BIN"), "requires native delivery")
class DeliveryCLI(unittest.TestCase):
    """Run the binary with synthetic credentials and only the expected GETs available."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.api = FakeGitHub(self.root, REPO)
        self.addCleanup(self.api.close)
        self.api.answer = self.answer
        self.sha = "a" * 40
        repo = dict(full_name=REPO)
        self.pr = dict(number=3, merged=True, merge_commit_sha=self.sha,
                       merged_at="2026-01-01T00:00:00Z", base=dict(ref="main", repo=repo))
        self.run_row = dict(id=7, repository=repo, head_repository=repo, head_sha=self.sha,
                            head_branch="main", path=".github/workflows/release.yml",
                            run_attempt=2, event="workflow_dispatch", status="completed",
                            run_started_at="2026-01-01T00:01:00Z",
                            conclusion="success", created_at="2026-01-01T00:01:00Z")
        self.job = dict(id=12, name="Roll out", head_sha=self.sha, status="completed",
                        conclusion="success", run_id=7, run_attempt=2,
                        html_url=f"https://github.com/{REPO}/actions/runs/7/job/12",
                        started_at="2026-01-01T00:03:00Z", completed_at="2026-01-01T00:04:00Z")
        self.artifact = dict(id=11, workflow_run=dict(id=7, head_sha=self.sha), name="receipt",
                             expired=False, created_at="2026-01-01T00:03:54Z")
        self.deployment = dict(id=55, environment="prod east", sha=self.sha,
                               performed_via_github_app=dict(slug="github-actions"),
                               created_at="2026-01-01T00:02:30Z")
        self.status = dict(state="success", environment="prod east", log_url=self.job["html_url"],
                           created_at="2026-01-01T00:04:01Z")
        self.runs = dict(total_count=1, workflow_runs=[self.run_row])
        self.jobs = dict(total_count=1, jobs=[self.job])
        self.paths = {
            "pulls/3": self.pr,
            f"actions/workflows/release.yml/runs?head_sha={self.sha}&per_page=100&page=1": self.runs,
            "actions/runs/7": self.run_row,
            "actions/runs/7/attempts/2/jobs?per_page=100&page=1": self.jobs,
            "actions/runs/7/artifacts?per_page=100&page=1": dict(total_count=1, artifacts=[self.artifact]),
            f"deployments?sha={self.sha}&environment=prod%20east&per_page=100&page=1": [self.deployment],
            "deployments/55/statuses?per_page=100&page=1": [self.status],
        }

    def answer(self, raw):
        path = raw.removeprefix(f"/repos/{REPO}/")
        return (200, self.paths[path]) if path in self.paths else (404, {})

    def observe(self, code, *extra, evidence=True):
        requirements = ("--environment", "prod east", "--artifact", "receipt") if evidence else ()
        result = lit(self.root, self.api.env(), "delivery", REPO, "--pr", "3",
                     "--workflow", "release.yml", "--job", "Roll out", *requirements, *extra)
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)
        self.assertTrue(all(method == "GET" for method, _ in self.api.calls))
        if code == 2:
            self.assertFalse(result.stdout)
            return
        report = json.loads(result.stdout)
        self.assertEqual(report["status"], "observed" if code == 0 else "unconfirmed")
        self.assertEqual(report["first_observed"] is None, code == 1)
        return report

    source_args = ("--run", "7", "--source-receipt", "selection")

    def selection(self, *, source=None, archive=None, **changes):
        import hashlib

        self.run_row["run_started_at"] = "2026-01-01T00:01:15Z"
        data = dict(schemaVersion=1, runId="7", runAttempt="2", ref="refs/heads/main",
                    sourceSha=source or self.sha, **changes)
        if archive is None:
            archive = self.source_zip(json.dumps(data))
        self.paths["actions/artifacts/13/zip"] = archive
        meta = dict(id=13, name="selection", expired=False, created_at="2026-01-01T00:02:00Z",
                    workflow_run=dict(id=7, head_sha=self.run_row["head_sha"], head_branch="main"),
                    digest="sha256:" + hashlib.sha256(archive).hexdigest(), size_in_bytes=len(archive))
        self.paths["actions/runs/7/artifacts?per_page=100&page=1"] = dict(
            total_count=2, artifacts=[meta, self.artifact])
        return meta

    def test_source_receipt_distinguishes_a_successful_workflow_from_what_it_shipped(self):
        self.selection(source="b" * 40)
        self.assertEqual(self.observe(0, "--run", "7")["first_observed"]["release_sha"], self.sha)
        self.assertFalse(any(p.endswith("/zip") for _, p in self.api.calls))
        report = self.observe(1, *self.source_args)
        self.assertIn("source", report["unconfirmed_runs"][0]["reason"])
        self.api.calls.clear()
        meta = self.selection(releaseSha=self.sha)
        row = self.observe(0, *self.source_args, "--timeline")["first_observed"]
        self.assertEqual(row["workflow_sha"], self.sha)
        self.assertEqual(row["release_sha"], self.sha)
        self.assertEqual(row["source_receipt"]["artifact_id"], 13)
        self.assertEqual(row["source_receipt"]["digest"], meta["digest"])
        self.assertEqual(row["artifact_id"], 11)
        self.assertEqual(row["deployment"]["id"], 55)
        self.assertEqual(sum("/artifacts?" in p for _, p in self.api.calls), 1)
        self.assertEqual(sum(p.endswith("/zip") for _, p in self.api.calls), 1)

    def test_source_receipt_proves_both_sides_of_an_intermediate_revision(self):
        head, source = "c" * 40, "b" * 40
        self.run_row["head_sha"] = self.job["head_sha"] = head

        def compare(base, tip):
            key = f"compare/{base}...{tip}?per_page=1"
            self.paths[key] = dict(status="ahead", merge_base_commit=dict(sha=base))
            return self.paths[key]

        compare(self.sha, head)
        self.selection()
        row = self.observe(0, *self.source_args, evidence=False)["first_observed"]
        self.assertEqual((row["relationship"], row["release_sha"], row["workflow_sha"]),
                         ("exact", self.sha, head))
        self.selection(source=source)
        left, right = compare(self.sha, source), compare(source, head)
        row = self.observe(0, *self.source_args, evidence=False)["first_observed"]
        self.assertEqual((row["relationship"], row["release_sha"], row["workflow_sha"]),
                         ("descendant", source, head))
        left["status"] = "diverged"
        self.observe(1, *self.source_args, evidence=False)
        left["status"] = "ahead"
        right["merge_base_commit"]["sha"] = self.sha
        self.observe(1, *self.source_args, evidence=False)

    def test_source_receipt_rejects_cross_run_and_ambiguous_evidence(self):
        for overrides in [dict(expired=True), dict(created_at="2026-01-01T00:01:02Z"),
                          dict(created_at="2026-01-01T00:04:01Z")]:
            self.selection().update(overrides)
            self.observe(1, *self.source_args)
        for k, v in [("id", 9), ("head_sha", "d" * 40), ("head_branch", "other")]:
            self.selection()["workflow_run"][k] = v
            self.observe(1, *self.source_args)
        self.selection()["name"] = "elsewhere"
        self.observe(1, *self.source_args)
        self.selection()
        self.artifact["name"] = "selection"
        self.observe(1, *self.source_args, evidence=False)
        self.assertFalse(any(p.endswith("/zip") for _, p in self.api.calls))

    def test_source_receipt_validates_identity_and_bytes(self):
        import io
        import warnings
        from zipfile import ZipFile, ZIP_DEFLATED

        data = dict(schemaVersion=1, runId=7, runAttempt=2, ref="refs/heads/main", sourceSha=self.sha)
        for patch, code in [({}, 0), (dict(runId=9), 1), (dict(runAttempt="1"), 1),
                            (dict(ref="refs/tags/main"), 1), (dict(releaseSha="d" * 40), 1),
                            (dict(schemaVersion=2), 2), (dict(sourceSha="a" * 10), 2)]:
            self.selection(archive=self.source_zip(json.dumps({**data, **patch})))
            self.observe(code, *self.source_args)
        raw = json.dumps(data)
        for body in [b"not a zip", self.source_zip(b"\xff"), self.source_zip("{}"),
                     self.source_zip('{"extra":' + '[' * 40 + '0' + ']' * 40 + ',' + raw[1:]),
                     self.source_zip('{"runId":"9","run\\u0049d":7,' + raw[1:]),
                     self.source_zip(" " * 65536 + raw), self.source_zip(raw, "../source.json")]:
            self.selection(archive=body)
            self.observe(2, *self.source_args)
        for name in ("source.json", "other.json"):
            out = io.BytesIO()
            with warnings.catch_warnings(), ZipFile(out, "w", compression=ZIP_DEFLATED) as z:
                warnings.filterwarnings("ignore", "Duplicate name")
                z.writestr("source.json", raw)
                z.writestr(name, raw)
            self.selection(archive=out.getvalue())
            self.observe(2, *self.source_args)
        self.selection()["digest"] = "sha256:" + "0" * 64
        self.observe(2, *self.source_args)
        self.selection()["size_in_bytes"] += 1
        self.observe(2, *self.source_args)
        self.api.calls.clear()
        self.selection()["size_in_bytes"] = 256 * 1024 + 1
        self.observe(2, *self.source_args)
        self.assertFalse(any(p.endswith("/zip") for _, p in self.api.calls))

    @staticmethod
    def source_zip(text, name="source.json"):
        import io
        from zipfile import ZipFile, ZIP_DEFLATED
        out = io.BytesIO()
        with ZipFile(out, "w", compression=ZIP_DEFLATED) as z:
            z.writestr(name, text)
        return out.getvalue()

    def test_source_receipt_requires_one_named_artifact_and_one_run(self):
        for args in [("--source-receipt", "selection"), ("--run", "7", "--source-receipt", " "),
                     (*self.source_args, "--run", "8"), (*self.source_args, "--source-receipt", "other")]:
            self.observe(2, *args)
        self.assertFalse(self.api.calls)

    def test_job_and_environment_timing_with_a_separate_lab_run(self):
        self.runs.update(total_count=2, workflow_runs=[dict(self.run_row, id=5), self.run_row])
        self.paths["actions/runs/5/attempts/2/jobs?per_page=100&page=1"] = dict(
            total_count=1, jobs=[dict(self.job, id=10, run_id=5, conclusion="skipped")])
        report = self.observe(0)
        self.assertNotIn("trusted_green_at", report)
        self.assertEqual(report["unconfirmed_runs"][0]["run_id"], 5)
        row = report["first_observed"]
        self.assertEqual(row["relationship"], "exact")
        self.assertEqual([row[k] for k in ("merge_to_run_seconds", "run_to_job_seconds",
                                         "job_seconds", "merge_to_job_completion_seconds")], [60, 120, 60, 240])
        self.assertEqual(row["deployment"]["created_to_start_seconds"], 30)
        self.assertEqual((row["attempt"], row["artifact_id"], row["deployment"]["id"]), (2, 11, 55))

    def delivery_steps(self):
        self.verify = dict(name="Verify", number=2, status="completed", conclusion="success",
                           started_at="2026-01-01T00:03:00Z", completed_at="2026-01-01T00:03:00Z")
        self.apply = dict(self.verify, name="Apply release", number=5, completed_at="2026-01-01T00:03:50Z")
        # Use step numbers, even with ties, gaps, and a shuffled response.
        other = dict(self.verify, name="Optional", number=3, conclusion="skipped",
                     started_at=None, completed_at=None)
        self.job["steps"] = [self.apply, other, self.verify]
        return ("--step", "Verify", "--step", "Apply release")

    def test_ordered_steps_use_only_the_observed_job_and_existing_requests(self):
        args = self.delivery_steps()
        baseline = self.observe(0, "--timeline")
        calls = self.api.calls.copy()
        self.api.calls.clear()
        report = self.observe(0, "--timeline", *args)
        self.assertEqual(self.api.calls, calls)
        self.assertEqual(report.pop("required_steps"), ["Verify", "Apply release"])
        self.assertEqual(report["first_observed"].pop("steps"), [
            {k: step[k] for k in ("name", "number", "started_at", "completed_at")}
            for step in (self.verify, self.apply)])
        self.assertEqual(report, baseline)
        with patch.dict(self.artifact, expired=True):
            self.observe(1, *args)
        with patch.dict(self.status, state="failure"):
            self.observe(1, *args)
        self.api.calls.clear()
        for wrong in [("--step", " "), ("--step", "Verify", "--step=Verify")]:
            self.observe(2, *wrong)
        self.assertEqual(self.api.calls, [])

    def test_successful_job_can_skip_or_reorder_required_steps(self):
        args = self.delivery_steps()
        for changes, reason in [
            (dict(name="apply release"), "step missing"),
            (dict(conclusion="skipped", started_at=None), "step has not succeeded"),
            (dict(conclusion="failure"), "step has not succeeded"),
            (dict(status="in_progress"), "step has not succeeded"),
            (dict(number=1), "step out of order"),
        ]:
            with self.subTest(changes=changes), patch.dict(self.apply, changes):
                self.observe(0)
                self.assertEqual(self.observe(1, *args)["unconfirmed_runs"], [
                    dict(run_id=7, step="Apply release", reason=reason)])
        self.job["steps"].append(dict(self.verify, number=6, conclusion="skipped"))
        self.assertEqual(self.observe(1, *args)["unconfirmed_runs"], [
            dict(run_id=7, step="Verify", reason="ambiguous step name")])
        self.observe(0, "--step=Apply release")

    def test_step_evidence_cannot_be_combined_across_jobs_or_runs(self):
        args = self.delivery_steps()
        self.runs.update(total_count=2, workflow_runs=[dict(self.run_row, id=5), self.run_row])
        earlier = dict(self.job, id=10, run_id=5, steps=[self.apply], completed_at="2026-01-01T00:03:55Z")
        self.paths["actions/runs/5/attempts/2/jobs?per_page=100&page=1"] = dict(total_count=1, jobs=[earlier])
        self.jobs.update(total_count=2, jobs=[self.job, dict(self.job, id=15, name="Another job")])
        with patch.dict(self.job, steps=[self.verify]):
            self.assertEqual([r["step"] for r in self.observe(1, *args, evidence=False)["unconfirmed_runs"]],
                             ["Verify", "Apply release"])
        self.assertEqual(self.observe(0, evidence=False)["first_observed"]["run_id"], 5)
        self.assertEqual(self.observe(0, *args, evidence=False)["first_observed"]["run_id"], 7)
        with patch.dict(self.job, run_attempt=1):
            self.observe(2, *args, evidence=False)

    def test_step_evidence_rejects_incomplete_or_inconsistent_metadata(self):
        args = self.delivery_steps()
        for changes in [dict(number=0), dict(number=2), dict(name=None), dict(started_at=None),
                        dict(started_at="2026-01-01T00:02:59Z"),
                        dict(started_at="2026-01-01T00:03:51Z"),
                        dict(completed_at="2026-01-01T00:04:01Z")]:
            with self.subTest(changes=changes), patch.dict(self.apply, changes):
                self.observe(2, *args)
        with patch.dict(self.verify, completed_at="2026-01-01T00:03:02Z"):
            self.observe(2, *args)
        self.job.pop("steps")
        self.observe(0)
        self.observe(2, *args)

    def parallel_jobs(self):
        self.prepare = dict(self.job, id=31, name="Prepare / Archive",
                            started_at="2026-01-01T00:01:20Z", completed_at="2026-01-01T00:02:10Z")
        self.gate = dict(self.job, id=32, name="Validate",
                         started_at="2026-01-01T00:01:40Z", completed_at="2026-01-01T00:02:30Z")
        self.jobs.update(total_count=3, jobs=[self.gate, self.job, self.prepare])
        return ("--prepare-job", self.prepare["name"], "--gate-job", self.gate["name"])

    def test_retry_window_excludes_copied_rows_but_keeps_the_original_clock(self):
        self.parallel_jobs()
        self.run_row["run_started_at"] = "2026-01-01T00:02:10Z"
        self.gate["started_at"] = "2026-01-01T00:02:15Z"
        # A copied job has a new id and the current attempt number. Even a
        # failure can be copied. Its old execution is outside this attempt.
        for result in ("success", "failure"):
            with self.subTest(result=result), patch.dict(self.prepare, conclusion=result):
                row = self.observe(0, "--timeline")["first_observed"]
                self.assertEqual(row["run_to_job_seconds"], 120)
                self.assertEqual(row["timeline"], dict(
                    before_first_job_seconds=75, gap_seconds=30, single_job_seconds=15,
                    parallel_seconds=0, longest_gap_seconds=30, longest_gap_started_at="2026-01-01T00:02:30Z"))
        self.gate.update(started_at="2026-01-01T00:01:30Z", completed_at="2026-01-01T00:01:50Z")
        row = self.observe(0, "--timeline")["first_observed"]
        self.assertEqual(row["timeline"]["before_first_job_seconds"], 120)
        self.assertEqual(row["timeline"]["gap_seconds"], 0)

    def test_retry_window_cannot_credit_an_earlier_rollout_or_hide_a_later_one(self):
        self.run_row["run_started_at"] = self.job["completed_at"]
        self.observe(1, "--run", "7")
        self.observe(1, "--timeline", evidence=False)
        self.runs.update(total_count=2, workflow_runs=[
            self.run_row, dict(self.run_row, id=8)])
        new = dict(self.job, id=19, run_id=8, started_at=self.job["completed_at"],
                   completed_at="2026-01-01T00:04:30Z")
        self.paths["actions/runs/8/attempts/2/jobs?per_page=100&page=1"] = dict(
            total_count=1, jobs=[new])
        row = self.observe(0, "--timeline", evidence=False)["first_observed"]
        self.assertEqual(row["job_id"], 19)
        self.assertEqual(row["timeline"]["before_first_job_seconds"], 180)

    def test_retry_window_checks_companion_even_with_current_steps_and_receipt(self):
        args = self.delivery_set()
        self.selection()
        self.observe(0, *self.source_args, *args)
        self.secondary.update(started_at="2026-01-01T00:01:01Z", completed_at="2026-01-01T00:01:14Z")
        self.secondary["steps"][0].update(started_at=self.secondary["started_at"],
                                           completed_at=self.secondary["completed_at"])
        report = self.observe(1, *self.source_args, *args)
        self.assertEqual(report["unconfirmed_runs"][0]["job"], "Publish")
        self.observe(1, "--verify-job", "Publish", evidence=False)
        with patch.dict(self.secondary, completed_at="2026-01-01T00:01:15.001Z"):
            self.observe(2, *args)

    def test_retry_window_requires_fresh_preparation_and_gate(self):
        args = self.parallel_jobs()
        self.run_row["run_started_at"] = self.prepare["started_at"]
        self.observe(0, *args)
        for job in (self.prepare, self.gate):
            with self.subTest(name=job["name"]), patch.dict(
                    job, started_at="2026-01-01T00:01:01Z", completed_at="2026-01-01T00:01:19Z"):
                self.observe(1, *args)

    def test_retry_window_rejects_ambiguous_bounds_without_discarding_invalid_jobs(self):
        self.parallel_jobs()
        for start in (None, "bad", "2026-01-01T00:00:59Z", "2026-01-01T00:03:00.001Z"):
            with self.subTest(start=start), patch.dict(self.run_row, run_started_at=start):
                self.observe(2)
        self.run_row["run_started_at"] = "2026-01-01T00:02:20Z"
        self.observe(2, "--timeline")  # unrelated gate straddles the restart
        self.observe(0)
        self.run_row["run_started_at"] = "2026-01-01T00:02:40Z"
        for changes in (dict(run_id=8), dict(run_attempt=1), dict(completed_at=None),
                        dict(completed_at="2026-01-01T00:01:19Z")):
            with self.subTest(changes=changes), patch.dict(self.prepare, **changes):
                self.observe(2, "--timeline")
        del self.run_row["run_started_at"]
        self.observe(2)
        # Older metadata with no attempt start is sufficient on a first run.
        self.run_row["run_attempt"] = self.job["run_attempt"] = 1
        self.paths["actions/runs/7/attempts/1/jobs?per_page=100&page=1"] = dict(
            total_count=1, jobs=[self.job])
        self.observe(0, "--timeline")

    def test_timeline_partitions_the_attempt_without_extra_reads_or_changing_evidence(self):
        args = self.parallel_jobs()
        # A third job overlaps both and continues into the rollout. A skipped
        # job has inverted timestamps, as observed on real Actions runs.
        extra = dict(self.job, name="Other", id=33, started_at="2026-01-01T00:02:00Z")
        skipped = dict(self.job, name="Unused", id=34, conclusion="skipped",
                       completed_at="2026-01-01T00:02:59Z")
        self.jobs["jobs"].extend([extra, skipped])
        self.jobs["total_count"] = 5
        baseline = self.observe(0, *args)
        calls = self.api.calls.copy()
        self.api.calls.clear()
        report = self.observe(0, *args, "--timeline")
        self.assertEqual(self.api.calls, calls)
        self.assertEqual(report["first_observed"].pop("timeline"), dict(
            before_first_job_seconds=20, gap_seconds=0, single_job_seconds=50,
            parallel_seconds=50, longest_gap_seconds=0, longest_gap_started_at=None))
        self.assertEqual(report, baseline)
        self.artifact.update(expired=True)
        self.observe(1, "--timeline")

    def test_timeline_separates_prior_attempts_and_finds_the_first_longest_gap(self):
        def timeline():
            return self.observe(0, "--timeline")["first_observed"]["timeline"]
        self.assertEqual(timeline(), dict(
            before_first_job_seconds=120, gap_seconds=0, single_job_seconds=0,
            parallel_seconds=0, longest_gap_seconds=0, longest_gap_started_at=None))
        self.parallel_jobs()
        self.prepare.update(completed_at="2026-01-01T00:01:30Z", conclusion="failure")
        self.gate.update(started_at="2026-01-01T00:02:00Z")
        self.assertEqual(timeline(), dict(
            before_first_job_seconds=20, gap_seconds=60, single_job_seconds=40,
            parallel_seconds=0, longest_gap_seconds=30, longest_gap_started_at="2026-01-01T00:01:30Z"))

    def test_timeline_rejects_mixed_or_incomplete_jobs_only_when_requested(self):
        self.parallel_jobs()
        for changes in [dict(run_attempt=1), dict(run_id=8), dict(head_sha="e" * 40),
                        dict(conclusion="skipped", run_id=8), dict(conclusion=None),
                        dict(status="waiting"), dict(started_at=None),
                        dict(started_at="2026-01-01T00:00:59Z"),
                        dict(completed_at="2026-01-01T00:01:10Z")]:
            with self.subTest(changes=changes), patch.dict(self.prepare, changes):
                self.observe(0)
                self.observe(2, "--timeline")

    def test_timeline_combines_pages_and_rounds_only_after_aggregation(self):
        self.parallel_jobs()
        self.prepare.update(started_at="2026-01-01T00:01:00Z", completed_at="2026-01-01T00:01:00.6Z")
        self.gate.update(started_at="2026-01-01T00:01:01Z", completed_at="2026-01-01T00:01:01.6Z")
        later = [dict(self.job, name="Later", id=i) for i in range(100, 198)]
        self.jobs.update(total_count=101, jobs=[self.job, self.prepare, *later])
        page = "actions/runs/7/attempts/2/jobs?per_page=100&page=2"
        self.paths[page] = dict(total_count=101, jobs=[self.gate])
        timeline = self.observe(0, "--timeline")["first_observed"]["timeline"]
        self.assertEqual(timeline["single_job_seconds"], 1)
        self.assertEqual(timeline["gap_seconds"], 118)
        self.assertEqual(timeline["longest_gap_started_at"], "2026-01-01T00:01:01.6Z")
        self.paths[page]["jobs"] = [self.prepare]
        self.observe(2, "--timeline")

    def test_delivery_waits_for_both_intervals_and_measures_only_their_intersection(self):
        args = self.parallel_jobs()
        for begin, end, duration, overlap, tail, gap in [
            ("01:20", "02:10", 50, 30, 0, 30),
            ("01:00", "01:30", 30, 0, 0, 30),
            ("02:30", "02:50", 20, 0, 20, 10),
            ("01:10", "03:00", 110, 50, 30, 0),
            ("01:50", "02:00", 10, 10, 0, 30),
            ("02:20", "02:40", 20, 10, 10, 20),
        ]:
            with self.subTest(begin=begin, end=end):
                self.prepare.update(started_at=f"2026-01-01T00:{begin}Z", completed_at=f"2026-01-01T00:{end}Z")
                row = self.observe(0, *args)["first_observed"]
                self.assertEqual(row["preparation"], dict(
                    prepare_job="Prepare / Archive", prepare_job_id=31, gate_job="Validate", gate_job_id=32,
                    prepare_seconds=duration, gate_seconds=50, overlap_seconds=overlap,
                    gate_to_ready_seconds=tail, ready_to_job_start_seconds=gap))
                self.assertEqual(row["deployment"]["id"], 55)
        self.assertNotIn("preparation", self.observe(0)["first_observed"])
        self.artifact.update(expired=True)
        self.observe(1, *args)

    def test_parallel_evidence_rejects_late_missing_duplicate_or_mismatched_jobs(self):
        args = self.parallel_jobs()
        for job in (self.prepare, self.gate):
            for code, changes in [
                (1, dict(name="unrelated")), (1, dict(conclusion="skipped")), (1, dict(conclusion="failure")),
                (1, dict(completed_at="2026-01-01T00:03:01Z")), (2, dict(head_sha="e" * 40)),
                (2, dict(started_at="2026-01-01T00:00:59Z")), (2, dict(completed_at="2026-01-01T00:01:00Z")),
                (2, dict(run_attempt=1)), (2, dict(run_id=3)),
            ]:
                with self.subTest(job=job["id"], changes=changes), patch.dict(job, changes):
                    self.observe(code, *args)
            with patch.dict(self.jobs, total_count=4, jobs=self.jobs["jobs"] + [dict(job, id=50)]):
                self.observe(1, *args)
        self.api.calls.clear()
        for wrong in (args[:2], args[2:], (*args[:3], "Roll out"), (*args[:3], args[1]), (*args[:3], " ")):
            self.observe(2, *wrong)
        self.assertEqual(self.api.calls, [])

    def source_statuses(self):
        head = "d" * 40
        self.pr["head"] = dict(sha=head)
        self.pages = f"commits/{head}/statuses?per_page=100&page="
        self.green = dict(context="Trusted source", creator=dict(login="github-actions[bot]"),
                          target_url=f"https://github.com/{REPO}/actions/runs/48",
                          created_at="2025-12-31T23:59:00Z", state="success")
        self.paths[self.pages + "1"] = [self.green]

    @staticmethod
    def commit_row(sha, *parents, date="2025-12-31T23:55:00Z"):
        return dict(sha=sha, parents=[dict(sha=p) for p in parents],
                    commit=dict(committer=dict(date=date), author=dict(date="2001-01-01T00:00:00Z")))

    def source_graph(self):
        self.source_statuses()
        self.pr["commits"] = 4
        self.commit_pages = "pulls/3/commits?per_page=100&page="
        a, b, c, head = [letter * 40 for letter in "abcd"]
        # Both sides share an ancestor. The second parent ties its timestamp.
        self.rows = [
            self.commit_row(head, c, b, date="2025-12-31T23:58:00Z"),
            self.commit_row(b, a),
            self.commit_row(c, a, date="2025-12-31T23:56:00Z"),
            self.commit_row(a, "e" * 40, date="2026-01-01T00:55:00+01:00"),
        ]
        self.paths[self.commit_pages + "1"] = self.rows

    def delivery_set(self):
        self.secondary = dict(self.job, name="Publish", id=13, completed_at="2026-01-01T00:06:00Z",
                              steps=[dict(name="Check=healthy", number=1, status="completed",
                                          conclusion="success", started_at="2026-01-01T00:05:00Z",
                                          completed_at="2026-01-01T00:05:50Z")])
        self.jobs.update(total_count=2, jobs=[self.secondary, self.job])
        return ("--verify-job", "Publish", "--verify-step", "Publish=Check=healthy")

    def test_delivery_set_measures_the_last_job_without_extra_reads_or_losing_primary_evidence(self):
        self.source_graph()
        self.pr["created_at"] = "2025-12-31T23:50:00Z"
        extra = self.delivery_set()
        options = ("--source-clock", "--context", "Trusted source", "--timeline", *self.delivery_steps())
        baseline = self.observe(0, *options)
        calls = self.api.calls.copy()
        self.api.calls.clear()
        report = self.observe(0, *options, *extra)
        self.assertEqual(self.api.calls, calls)
        self.assertEqual(report.pop("required_jobs"), {"Publish": ["Check=healthy"]})
        aggregate = report["first_observed"].pop("all_jobs")
        self.assertEqual(report, baseline)
        self.assertEqual(aggregate.pop("additional_jobs"), [dict(
            name="Publish", job_id=13, started_at=self.secondary["started_at"],
            completed_at=self.secondary["completed_at"], steps=[dict(
                name="Check=healthy", number=1, started_at="2026-01-01T00:05:00Z",
                completed_at="2026-01-01T00:05:50Z")])])
        self.assertEqual(aggregate, dict(completed_at=self.secondary["completed_at"],
                                         after_primary_seconds=120, merge_to_completion_seconds=360,
                                         trusted_green_to_completion_seconds=420,
                                         earliest_to_completion_seconds=660, open_to_completion_seconds=960))
        for row, changes in [(self.status, dict(state="failure")), (self.artifact, dict(expired=True)),
                             (self.apply, dict(conclusion="failure")), (self.green, dict(state="pending")),
                             (self.secondary["steps"][0], dict(conclusion="skipped"))]:
            with self.subTest(changes=changes), patch.dict(row, changes):
                clock = self.observe(1, *options, *extra)["source_clock"]
                self.assertIsNone(clock["earliest_to_job_completion_seconds"])
                self.assertIsNone(clock["pull_request"]["open_to_job_completion_seconds"])

    def test_delivery_set_cannot_combine_partial_runs_and_ranks_by_last_completion(self):
        args = self.delivery_set()
        self.runs.update(total_count=2, workflow_runs=[self.run_row, dict(self.run_row, id=5)])
        primary = dict(self.job, id=14, run_id=5, completed_at="2026-01-01T00:05:00Z")
        publish = dict(self.secondary, id=15, run_id=5, completed_at="2026-01-01T00:05:50Z")
        path = "actions/runs/5/attempts/2/jobs?per_page=100&page=1"
        self.paths[path] = dict(total_count=2, jobs=[primary, publish])
        self.assertEqual(self.observe(0, evidence=False)["first_observed"]["run_id"], 7)
        for _ in range(2):
            observed = self.observe(0, *args, evidence=False)["first_observed"]
            self.assertEqual(observed["run_id"], 5)
            self.assertEqual(observed["all_jobs"]["after_primary_seconds"], 50)
            self.runs["workflow_runs"].reverse()
        with patch.dict(primary, conclusion="skipped"), patch.dict(self.secondary, name="publish"):
            self.observe(1, *args, evidence=False)
        with patch.dict(publish, completed_at=self.secondary["completed_at"]):
            self.assertEqual(self.observe(0, *args, evidence=False)["first_observed"]["run_id"], 5)

    def test_delivery_set_checks_every_name_attempt_and_step(self):
        args = self.delivery_set()
        for changes, reason in [(dict(name="publish"), "job missing"), (dict(status="queued"), "job has not succeeded"),
                                (dict(conclusion="skipped"), "job has not succeeded")]:
            with self.subTest(changes=changes), patch.dict(self.secondary, changes):
                self.assertEqual(self.observe(1, *args)["unconfirmed_runs"],
                                 [dict(job="Publish", run_id=7, reason=reason)])
        duplicate = dict(self.secondary, id=14, conclusion="skipped")
        with patch.dict(self.jobs, total_count=3, jobs=[*self.jobs["jobs"], duplicate]):
            self.assertEqual(self.observe(1, *args)["unconfirmed_runs"][0]["reason"], "ambiguous job name")
        with patch.dict(self.secondary, steps=[]):
            self.assertEqual(self.observe(1, *args)["unconfirmed_runs"],
                             [dict(job="Publish", step="Check=healthy", run_id=7, reason="step missing")])
        for changes in [dict(head_sha="b" * 40), dict(run_attempt=1), dict(run_id=9), dict(id=0),
                        dict(started_at="2026-01-01T00:00:00Z"), dict(completed_at=None), dict(steps=None)]:
            with self.subTest(changes=changes), patch.dict(self.secondary, changes):
                self.observe(2, *args)
        with patch.dict(self.jobs, total_count=3, jobs=[*self.jobs["jobs"], dict(duplicate, name=None)]):
            self.observe(2, *args)
        self.secondary.update(completed_at=self.job["started_at"])
        self.observe(2, *args)
        self.jobs.update(total_count=3, jobs=[*self.jobs["jobs"], dict(self.job, name="Check", id=15)])
        result = self.observe(0, *args[:2], "--verify-job=Check")["first_observed"]["all_jobs"]
        self.assertEqual(result["after_primary_seconds"], 0)
        self.assertEqual(result["completed_at"], self.job["completed_at"])
        self.assertEqual([row["job_id"] for row in result["additional_jobs"]], [15, 13])
        self.assertNotIn("earliest_to_completion_seconds", result)

    def test_delivery_set_keeps_steps_local_and_rounds_the_complete_interval_once(self):
        args = self.delivery_set()
        self.source_graph()
        self.pr["created_at"] = "2025-12-31T23:49:59.200Z"
        self.job["completed_at"] = "2026-01-01T00:04:00.900Z"
        self.secondary.update(completed_at="2026-01-01T00:06:00.300Z")
        self.secondary["steps"].append(dict(self.secondary["steps"][0], name="Verify", number=2,
                                           started_at="2026-01-01T00:05:50Z"))
        options = ("--r", "7", "--source-clock", *self.delivery_steps(), *args, "--verify-step", "Publish=Verify")
        report = self.observe(0, *options)
        all_jobs = report["first_observed"]["all_jobs"]
        self.assertEqual(report["required_jobs"]["Publish"], ["Check=healthy", "Verify"])
        self.assertEqual(all_jobs["after_primary_seconds"], 119)
        self.assertEqual(all_jobs["open_to_completion_seconds"], 961)
        self.assertEqual(all_jobs["earliest_to_completion_seconds"], 660)
        self.assertNotIn("trusted_green_to_completion_seconds", all_jobs)
        self.secondary["steps"].pop()
        self.assertEqual(self.observe(1, *options)["unconfirmed_runs"],
                         [dict(job="Publish", run_id=7, step="Verify", reason="step missing")])

    def test_delivery_set_refuses_ambiguous_or_unused_requirements_before_reading(self):
        args = self.delivery_set()
        for wrong in (("--verify-job", " "), ("--verify-job", "Roll out"), args[2:],
                      (*args, *args[:2]), (*args, *args[2:]), (*args, "--verify-step", "Publish= "),
                      (*args, "--verify-step", "Publish"), (*args, "--verify-step", "Other=X"),
                      (*args, "--verify-job", "Publish=Check"), (*args, "--job", "Another"),
                      (*args, "--prepare-job", "Publish", "--gate-job", "Check")):
            with self.subTest(wrong=wrong):
                self.observe(2, *wrong)
        self.assertEqual(self.api.calls, [])

    def test_source_clock_keeps_the_entire_visible_history_and_delivery_requirements(self):
        self.source_graph()
        options = ("--context", "Trusted source", "--timeline", *self.delivery_steps())
        before = self.observe(0, *options)
        self.assertFalse(any("/commits?" in path for _, path in self.api.calls))
        report = self.observe(0, "--source-clock", *options)
        clock = report.pop("source_clock")
        self.assertEqual(before, report)
        self.assertEqual(clock, dict(
            basis="pr_committer_dates", commit_count=4, head_sha="d" * 40,
            earliest_commits=["a" * 40, "b" * 40], earliest_committed_at="2025-12-31T23:55:00Z",
            head_committed_at="2025-12-31T23:58:00Z", earliest_to_head_seconds=180,
            earliest_to_trusted_green_seconds=240, earliest_to_merge_seconds=300,
            earliest_to_job_completion_seconds=540))
        self.rows.reverse()
        self.assertEqual(self.observe(0, "--source-clock", *options)["source_clock"], clock)
        for item, changes in [(self.artifact, dict(expired=True)), (self.apply, dict(conclusion="failure")),
                              (self.status, dict(state="failure")), (self.green, dict(state="pending"))]:
            with self.subTest(change=changes), patch.dict(item, changes):
                partial = self.observe(1, "--source-clock", *options)["source_clock"]
                self.assertIsNone(partial["earliest_to_job_completion_seconds"])
                self.assertEqual(partial["earliest_to_merge_seconds"], 300)

    def test_source_clock_keeps_pr_age_when_the_entire_visible_history_changes(self):
        self.source_graph()
        options = ("--source-clock", "--context", "Trusted source", *self.delivery_steps())
        original = self.observe(0, *options)["source_clock"]
        calls = list(self.api.calls)
        self.api.calls.clear()
        self.pr["created_at"] = "2026-01-01T00:00:00+01:00"
        clock = self.observe(0, *options)["source_clock"]
        self.assertEqual(self.api.calls, calls)
        window = clock.pop("pull_request")
        self.assertEqual(clock, original)
        self.assertEqual(window, dict(opened_at="2025-12-31T23:00:00Z",
                                      open_to_merge_seconds=3600, open_to_job_completion_seconds=3840,
                                      seconds_before_earliest_commit=3300))

        # Replace all four commits, including the tip. A new visible history
        # can make the Git estimate shorter without moving the PR's opening.
        new_head = "f" * 40
        self.pr.update(commits=1, head=dict(sha=new_head))
        self.rows[:] = [self.commit_row(new_head, date="2025-12-31T23:59:30Z")]
        changed = self.observe(0, "--source-clock")["source_clock"]
        self.assertEqual(changed["earliest_to_job_completion_seconds"], 270)
        self.assertEqual(changed["pull_request"], dict(window, seconds_before_earliest_commit=3570))

    def test_source_clock_separates_pr_opening_from_green_and_delivery_evidence(self):
        self.source_graph()
        options = ("--source-clock", "--context", "Trusted source", *self.delivery_steps())
        # An existing green commit may become a PR later.
        self.pr["created_at"] = "2025-12-31T23:59:30Z"
        clock = self.observe(0, *options)["source_clock"]
        self.assertEqual(clock["earliest_to_trusted_green_seconds"], 240)
        self.assertEqual(clock["pull_request"], dict(opened_at=self.pr["created_at"],
                         open_to_merge_seconds=30, open_to_job_completion_seconds=270,
                         seconds_before_earliest_commit=0))
        for item, changes in [(self.artifact, dict(expired=True)), (self.apply, dict(conclusion="failure")),
                              (self.status, dict(state="failure")), (self.green, dict(state="pending"))]:
            with self.subTest(changes=changes), patch.dict(item, changes):
                partial = self.observe(1, *options)["source_clock"]
                self.assertIsNone(partial["pull_request"]["open_to_job_completion_seconds"])
                self.assertEqual(partial["pull_request"]["open_to_merge_seconds"], 30)

        for bad in (None, "bad-date", "2026-01-01T00:00:01Z"):
            with self.subTest(opened=bad), patch.dict(self.pr, created_at=bad):
                self.observe(2, "--source-clock")
                self.assertNotIn("source_clock", self.observe(0))

    def test_source_clock_rejects_unrelated_or_inconsistent_history(self):
        self.source_graph()
        head, b, c, a = self.rows
        for row, changes in [
            (self.pr, dict(commits=0)), (self.pr, dict(commits=3)), (self.pr, dict(commits=5)),
            (self.pr, dict(commits=251)), (self.pr, dict(head=dict(sha="1" * 40))),
            (a, dict(sha=b["sha"])), (a, dict(sha="bad")),
            (a, dict(commit={})), (a, dict(parents=None)), (a, dict(parents=[dict(sha="bad")])),
            (a, dict(parents=[dict(sha="0" * 40)])), (a, dict(parents=[dict(sha="e" * 64)])),
            (head, dict(parents=[dict(sha=b["sha"])])),  # c disconnected
            (a, dict(parents=[dict(sha=b["sha"])])),  # equal-date cycle
            (a, dict(parents=[dict(sha=head["sha"])])),
            (head, dict(parents=head["parents"] * 2)),
            (b["commit"]["committer"], dict(date="2025-12-30T00:00:00Z")),
            (head["commit"]["committer"], dict(date="2026-01-01T00:00:01Z")),
            (head["commit"]["committer"], dict(date="bad")),
        ]:
            with self.subTest(change=changes), patch.dict(row, changes):
                self.observe(2, "--source-clock")
        with patch.dict(self.green, created_at="2025-12-31T23:57:59Z"):
            self.observe(2, "--source-clock", "--context", "Trusted source")
        self.observe(0, "--source-clock")

    def test_source_clock_requires_complete_pages_and_counts_each_commit_once(self):
        rows = [self.commit_row(f"{i:040x}", f"{i-1:040x}") for i in range(2, 252)]
        pages = "pulls/3/commits?per_page=100&page="
        self.pr.update(commits=250, head=dict(sha=rows[-1]["sha"]))
        for page in range(3):
            self.paths[pages + str(page + 1)] = rows[100*page:100*(page+1)]
        clock = self.observe(0, "--source-clock")["source_clock"]
        self.assertEqual(len(clock["earliest_commits"]), 250)
        self.assertIsNone(clock["earliest_to_trusted_green_seconds"])
        with patch.dict(self.paths, {pages+"2": rows[:100]}):
            self.observe(2, "--source-clock")
        with patch.dict(self.paths, {pages+"2": rows[100:199]}):
            self.observe(2, "--source-clock")
        self.pr.update(commits=100, head=dict(sha=rows[99]["sha"]))
        self.observe(2, "--source-clock")  # Another page exists despite the stated count.
        self.paths[pages+"2"] = []
        self.assertEqual(self.observe(0, "--source-clock")["source_clock"]["commit_count"], 100)

    def test_measure_green_streak_on_source_across_pages(self):
        self.source_statuses()
        self.paths[self.pages + "1"] = [
            dict(self.green, created_at="2026-01-01T00:01:00Z", state="failure"),
            self.green, *[dict(self.green, context="other", state="pending")] * 98,
        ]
        self.paths[self.pages + "2"] = [
            dict(self.green, created_at="2025-12-31T23:58:00Z"),
            dict(self.green, created_at="2025-12-31T23:57:00Z", state="pending"),
            dict(self.green, created_at="2025-12-31T23:56:00Z"),
        ]
        report = self.observe(0, "--context", "Trusted source")
        self.assertEqual(report["source_head"], self.pr["head"]["sha"])
        self.assertEqual(report["trusted_green_at"], "2025-12-31T23:58:00Z")
        self.assertEqual(report["trusted_green_to_merge_seconds"], 120)
        self.assertEqual(report["trusted_green_to_job_completion_seconds"], 360)
        self.artifact.update(expired=True)
        report = self.observe(1, "--context", "Trusted source")
        self.assertEqual(report["trusted_green_to_merge_seconds"], 120)
        self.assertIsNone(report["trusted_green_to_job_completion_seconds"])

    def test_do_not_substitute_a_prior_success_or_a_late_retry(self):
        self.source_statuses()
        for changes in [dict(state="pending"), dict(state="failure"), dict(creator=None),
                        dict(creator=dict(login="someone")),
                        dict(target_url="https://github.com/other/repo/actions/runs/48"),
                        dict(target_url=self.green["target_url"] + "/job/9")]:
            with self.subTest(changes=changes):
                self.paths[self.pages + "1"] = [
                    dict(self.green, created_at="2026-01-01T00:00:01Z"),
                    dict(self.green, created_at="2026-01-01T00:00:00Z", **changes),
                    self.green,
                ]
                report = self.observe(1, "--context", "Trusted source")
                self.assertIsNone(report["trusted_green_at"])
                self.assertIsNone(report["trusted_green_to_merge_seconds"])
                self.assertIsNone(report["trusted_green_to_job_completion_seconds"])
        self.observe(1, "--context", "Other source")
        self.observe(0)

    def test_incomplete_or_inconsistent_source_history_is_an_error(self):
        self.source_statuses()
        self.paths[self.pages + "1"] = [self.green] * 100  # page two is unavailable
        self.observe(2, "--context", "Trusted source")
        self.paths[self.pages + "1"] = [self.green, dict(self.green, created_at="2025-12-31T23:59:50Z")]
        self.observe(2, "--context", "Trusted source")
        self.green.update(created_at="bad")
        self.observe(2, "--context", "Trusted source")
        self.pr.update(head=dict(sha="../bad"))
        self.observe(2, "--context", "Trusted source")
        self.api.calls.clear()
        self.observe(2, "--context", " ")
        self.assertEqual(self.api.calls, [])

    def test_reject_unrelated_or_incomplete_evidence(self):
        for row, key, wrong in [
            (self.run_row, "path", ".github/workflows/other.yml"),
            (self.run_row, "head_branch", "test"),
            (self.run_row, "event", "pull_request_target"),
            (self.run_row, "head_repository", dict(full_name="fork/repo")),
            (self.run_row, "conclusion", "failure"),
            (self.run_row, "created_at", "2025-12-31T23:59:59Z"),
            (self.job, "name", "Roll out preview"),
            (self.job, "conclusion", "skipped"),
            (self.job, "status", "waiting"),
            (self.artifact, "expired", True),
            (self.artifact, "created_at", "2026-01-01T00:01:05Z"),
            (self.artifact, "name", "receipt-lab"),
            (self.artifact, "workflow_run", dict(id=6, head_sha=self.sha)),
            (self.deployment, "sha", "b" * 40),
            (self.deployment, "performed_via_github_app", dict(slug="other")),
            (self.status, "log_url", self.job["html_url"] + "3"),
            (self.status, "environment", "lab"),
            (self.status, "state", "waiting"),
        ]:
            with self.subTest(key=key, wrong=wrong), patch.dict(row, {key: wrong}):
                self.observe(1)
        self.jobs.update(total_count=2, jobs=[self.job, dict(self.job, id=14)])
        self.observe(1)
        self.runs.update(total_count=0, workflow_runs=[])
        self.observe(1)

    def test_refuse_to_guess_from_inconsistent_records(self):
        for row, changes in [
            (self.pr, dict(merged=False)),
            (self.pr, dict(merge_commit_sha="../bad")),
            (self.runs, dict(total_count=1001)),
            (self.jobs, dict(total_count=2)),
            (self.job, dict(run_attempt=1)),
            (self.job, dict(head_sha="c" * 40)),
            (self.job, dict(completed_at="2026-01-01T00:02:00Z")),
        ]:
            with self.subTest(changes=changes), patch.dict(row, changes):
                self.observe(2, evidence=False)
        self.api.calls.clear()
        self.observe(2, "--workflow", "../other.yml")
        self.assertEqual(self.api.calls, [])

    def test_later_release_requires_explicit_run_and_verified_ancestry(self):
        later = "b" * 40
        self.run_row.update(head_sha=later)
        self.job.update(head_sha=later)
        self.observe(1, evidence=False)
        comparison = dict(status="diverged", merge_base_commit=dict(sha="c" * 40))
        self.paths[f"compare/{self.sha}...{later}?per_page=1"] = comparison
        self.observe(1, "--run", "7", evidence=False)
        comparison.update(status="ahead")
        self.observe(1, "--run", "7", evidence=False)
        comparison["merge_base_commit"]["sha"] = self.sha
        report = self.observe(0, "--run", "7", evidence=False)
        self.assertEqual(report["first_observed"]["relationship"], "descendant")
