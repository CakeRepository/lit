from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, call, patch

from concurrent_merge.intake import Intake, UncertainPush
from concurrent_merge.engine import Repo
from concurrent_merge.intake_audit import attempts, queue_visits, source_latency
from concurrent_merge.intake_guard import (
    eligibility,
    manifest,
    batch_name,
    Ineligible,
    pull_many,
    verify_sources,
)


class IntakeTests(unittest.TestCase):
    def test_direct_push_requires_the_whole_result_or_a_confirmed_rejection(self):
        from concurrent_merge.intake import observed_direct_push

        edits = [("pin", "head", ""), ("active", "lock", "next"), ("main", "base", "tip")]
        after = b"tip\tmain\nnext\tactive\n"
        before = b"lock\tactive\nbase\tmain\nhead\tpin\n"
        refused = b"!\ttip:main\t[remote rejected] (protected branch)\n"

        def check(rows, report=b""):
            return observed_direct_push(edits, "main", report, rows)

        self.assertTrue(check(after))
        self.assertFalse(check(before, refused))
        for rows in [b"", after.rstrip(), after + b"head\tpin\n", after * 2, b"tip\tmain\n",
                     b"tip\tmain\nlock\tactive\n", b"later\tmain\nnext\tactive\n"]:
            with self.subTest(rows=rows), self.assertRaises(UncertainPush):
                check(rows, refused)
        for report in [b"", refused * 2, b"!\ttip:other\t[remote rejected]\n",
                       b"!\ttip:main\t[remote failure] (remote failed to report status)\n"]:
            with self.subTest(report=report), self.assertRaises(UncertainPush):
                check(before, report)

    def test_failed_direct_read_stops_before_another_write(self):
        repo = Mock()
        api = Intake("owner/repo", "main", "trusted", repo)
        repo.run.reset_mock()
        repo.run.side_effect = [Mock(returncode=1, stdout=b"", stderr=b"connection lost"),
                                RuntimeError("read failed")]
        with self.assertRaisesRegex(UncertainPush, "Direct push outcome uncertain"):
            api.land({}, "lock", dict(base="base", tip="tip", members=[[1, "head"]], remaining=[]))
        self.assertEqual([call.args[0] for call in repo.run.call_args_list], ["push", "ls-remote"])

    def test_uncertain_parallel_push_stops_the_primary_lane_too(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        refs = {api.active: "lock", "refs/heads/lit/parallel/main": "other"}
        with (patch.object(api, "refs", return_value=refs) as read,
              patch.object(api, "state", return_value={"tip": "tip"}),
              patch.object(api, "advance_parallel", side_effect=UncertainPush()),
              patch.object(api, "advance") as advance):
            with self.assertRaises(UncertainPush):
                api.drain(wait=False)
            read.assert_called_once()
            advance.assert_not_called()

    def test_a_retry_optional_job_or_replaced_group_cannot_trigger_an_early_split(self):
        from concurrent_merge.intake_guard import failed_queue_check
        red = dict(name="suite", isRequired=True, status="COMPLETED", conclusion="FAILURE",
                   checkSuite=dict(app=dict(slug="github-actions")))
        def page(oid, nodes, after=None):
            contexts = dict(nodes=nodes, pageInfo=dict(hasNextPage=bool(after), endCursor=after))
            entry = dict(position=1, headCommit=dict(oid=oid, statusCheckRollup=dict(contexts=contexts)))
            return dict(repository=dict(pullRequest=dict(headRefOid="tip", mergeQueueEntry=entry)))
        for second, expected in [
            (page("group", [dict(red, status="IN_PROGRESS")]), None),
            (page("replacement", [red]), None),
            (page("group", [dict(red, name="optional", isRequired=False)]), "suite"),
        ]:
            with patch("concurrent_merge.intake_guard.graphql", side_effect=[page("group", [red], "next"), second]):
                self.assertEqual(failed_queue_check("o/r", 3, "tip", "group"), expected)
        with patch("concurrent_merge.intake_guard.graphql", return_value=page("group", [
            dict(red, isRequired=False), dict(red, checkSuite=dict(app=dict(slug="other")))])):
            self.assertIsNone(failed_queue_check("o/r", 3, "tip", "group"))

    def test_round_log_measures_each_source_from_its_own_green_time(self):
        from concurrent_merge.intake import log_round
        row = dict(started="2026-11-26T12:03:00Z", source_green_at={"1": "2026-11-26T12:01:00Z",
                                                                   "2": "2026-11-26T12:02:00Z"})
        with patch("builtins.print") as output:
            log_round(row, "2026-11-26T12:04:00Z", True)
        self.assertEqual([c.args[0] for c in output.call_args_list],
                         ["Round duration: 60s", "Source #1 checks-to-main: 180s", "Source #2 checks-to-main: 120s"])

    def test_only_a_conversion_to_draft_holds_a_new_batch(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        record = dict(tip="head", members=[[1, "source"]])
        draft = dict(state="OPEN", number=2, headRefOid="head", baseRefName="main", isDraft=True)
        for events in ([], [{"__typename": "ConvertToDraftEvent"}]):
            # GitHub counts unrelated timeline items even when the filtered nodes are empty.
            timeline = dict(nodes=events, totalCount=6)
            with (
                self.subTest(events=events),
                patch.object(api, "batch_pr", return_value=draft),
                patch("concurrent_merge.intake.aboard", return_value=({}, [])),
                patch("concurrent_merge.intake.pull", return_value=(draft, None)),
                patch("concurrent_merge.intake.graphql", return_value={"repository": {"pullRequest": {"timelineItems": timeline}}}) as query,
                patch("concurrent_merge.intake.ready_for_review") as ready,
            ):
                self.assertEqual(api.advance({}, "lock", record), not events)
                self.assertIn("itemTypes:[CONVERT_TO_DRAFT_EVENT]){nodes", query.call_args.args[0])
                if events:
                    ready.assert_not_called()
                else:
                    ready.assert_called_once_with("owner/repo", 2)

    def test_native_admission_resumes_after_a_partial_request(self):
        intake = Intake("owner/repo", "main", "trusted", Mock(), original_prs_only=True)
        started = "2026-11-23T00:00:00Z"
        heads = {n: str(n) * 40 for n in range(1, 6)}
        members = list(heads.items())
        record = {"originals": [(n, h, started) for n, h in members]}
        refs = {f"refs/heads/lit/ready/{n}": h for n, h in members}
        sources = {
            n: (
                {
                    "id": f"PR{n}",
                    "number": n,
                    "headRefOid": h,
                    "isInMergeQueue": n == 1,
                },
                h,
            )
            for n, h in members
        }
        # Already queued, previously removed, newly ready, pin withdrawn, new unresolved review.
        sources[4] = (sources[4][0], None)
        removals = {"nodes": [{"createdAt": started}]}

        def timeline(query, variables):
            events = removals if variables["n"] == 2 else {"nodes": []}
            return {"repository": {"pullRequest": {"timelineItems": events}}}

        with (
            patch("concurrent_merge.intake.pull_many", return_value=sources),
            patch("concurrent_merge.intake.graphql", side_effect=timeline),
            patch(
                "concurrent_merge.intake.eligibility",
                side_effect=lambda r, b, p, h, c: "unresolved review"
                if p["number"] == 5
                else None,
            ),
            patch("concurrent_merge.intake.enqueue") as enqueue,
            patch.object(intake, "finish") as finish,
        ):
            self.assertTrue(intake.drain_originals(refs, "lock", record))
        enqueue.assert_called_once_with("PR3", heads[3])
        finish.assert_called_once_with(refs, "lock", record, members)

    def test_native_intake_persists_heads_before_submitting_any_original(self):
        intake = Intake("owner/repo", "main", "trusted", Mock(), original_prs_only=True)
        refs = {
            intake.target: "a" * 40,
            "refs/heads/lit/ready/1": "b" * 40,
            "refs/heads/lit/ready/2": "c" * 40,
        }
        with (
            patch.object(
                intake, "refs", side_effect=[refs, RuntimeError("interrupted")]
            ),
            patch.object(intake, "fetch_commits"),
            patch.object(intake, "record", return_value="lock") as save,
            patch.object(intake, "push") as push,
            patch.object(intake, "assemble") as wrapper,
            patch("concurrent_merge.intake.enqueue") as enqueue,
        ):
            with self.assertRaisesRegex(RuntimeError, "interrupted"):
                intake._drain()
        self.assertEqual(
            [(n, h) for n, h, _ in save.call_args.args[0]["originals"]],
            [(1, "b" * 40), (2, "c" * 40)],
        )
        push.assert_called_once_with([(intake.active, "", "lock")])
        wrapper.assert_not_called()
        enqueue.assert_not_called()

    def test_cold_git_fetch_transfers_multiple_exact_heads_and_warm_read_is_local(self):
        with tempfile.TemporaryDirectory() as temp:
            source = Repo(Path(temp) / "source.git")
            destination = Repo(Path(temp) / "destination.git")
            for repo in (source, destination):
                subprocess.run(
                    ["git", "init", "--quiet", "--bare", repo.path], check=True
                )
            tree = source.out("mktree", data=b"")
            heads = [
                source.out(
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.org",
                    "commit-tree",
                    tree,
                    "-m",
                    m,
                )
                for m in ("one", "two")
            ]
            for i, head in enumerate(heads):
                source.run("update-ref", f"refs/heads/source{i}", head)
            intake = Intake("owner/repo", "main", "trusted", destination)
            intake.url = str(source.path)
            with patch.object(destination, "run", wraps=destination.run) as git:
                intake.fetch_commits([*heads, heads[0]])
                self.assertIn("fetch", [call.args[0] for call in git.call_args_list])
                git.reset_mock()
                intake.fetch_commits(list(reversed(heads)))
                self.assertNotIn("fetch", [call.args[0] for call in git.call_args_list])
                with self.assertRaises(Ineligible):
                    intake.fetch_commits([tree])
            # Local refs name what is already here, so the next fetch downloads only what is new.
            have = lambda: destination.out(
                "for-each-ref", "--format=%(objectname)", "refs/lit/have/"
            ).split()
            self.assertEqual(sorted(have()), sorted(heads))
            intake.fetch_commits(heads[:1])
            self.assertEqual(have(), heads[:1])

    def test_cached_git_verification_rejects_changed_lock_members(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        row = dict(base="base", tip="tip", members=[[1, "head"]])
        api.repo.out.side_effect = [
            json.dumps(row),
            json.dumps(row),
            json.dumps(dict(row, members=[[2, "other"]])),
        ]
        with (
            patch.object(api, "fetch_commits"),
            patch(
                Intake.__module__ + ".manifest", return_value=[(1, "head")]
            ) as reconstruct,
        ):
            api.state("first")
            api.state("second")
            with self.assertRaises(Ineligible):
                api.state("tampered")
            reconstruct.assert_called_once()

    def test_alternating_lanes_reuse_only_the_two_most_recent_exact_graphs(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        a = dict(base="base", tip="a", members=[[1, "first"]])
        b = dict(base="base", tip="b", members=[[2, "second"]])
        c = dict(a, base="moved")
        rows = [a, b, dict(a, remaining=[b["members"]]), dict(b, members=a["members"]), c, b, a]
        api.repo.out.side_effect = [json.dumps(row) for row in rows]
        graphs = {"a": [(1, "first")], "b": [(2, "second")]}
        with (
            patch.object(api, "fetch_commits"),
            patch(Intake.__module__ + ".manifest", side_effect=lambda repo, name, tip, base: graphs[tip]) as rebuild,
        ):
            for i, row in enumerate(rows):
                if i == 3:
                    with self.assertRaises(Ineligible):
                        api.state(str(i))
                else:
                    self.assertEqual(api.state(str(i)), row)
            self.assertEqual([attempt.args[2:] for attempt in rebuild.call_args_list],
                             [("a", "base"), ("b", "base"), ("a", "moved"), ("a", "base")])

    def test_bulk_reads_bind_every_pin_and_page_to_its_source(self):
        def threads(more=False, resolved=True):
            return dict(
                nodes=[dict(isResolved=resolved)],
                pageInfo=dict(hasNextPage=more, endCursor="cursor"),
            )

        def respond(query, variables):
            if "after" in variables:
                self.assertEqual((variables["n"], variables["after"]), (9, "cursor"))
                return {
                    "repository": {
                        "pullRequest": {
                            "headRefOid": "9",
                            "reviewThreads": threads(resolved=False),
                        }
                    }
                }
            data = {}
            for n in range(1, 28):
                if f"p{n}:pullRequest(" in query:
                    data[f"p{n}"] = dict(
                        number=n, headRefOid=str(n), reviewThreads=threads(more=n == 9)
                    )
                    data[f"r{n}"] = {"target": {"oid": str(n)}}
            return {"repository": data}

        module = pull_many.__module__
        with patch(module + ".graphql", side_effect=respond) as read:
            rows = pull_many("owner/repo", list(range(1, 28)) + [1])
            self.assertEqual(read.call_count, 3)
            self.assertEqual(
                [n for n, (pr, pin) in rows.items() if pr["unresolvedReview"]], [9]
            )
            self.assertTrue(
                all(pin == pr["headRefOid"] == str(n) for n, (pr, pin) in rows.items())
            )
        with patch(module + ".graphql") as read:
            with self.assertRaises(Ineligible):
                pull_many("owner/repo", ["1"])
            read.assert_not_called()
        with patch(module + ".pull_many", return_value={1: (None, "replaced")}):
            with self.assertRaisesRegex(Ineligible, "withdrawn or replaced"):
                verify_sources("owner/repo", "main", [(1, "pinned")], "trusted")

    def test_bulk_review_pagination_rejects_source_change(self):
        first = dict(
            number=2,
            headRefOid="old",
            reviewThreads=dict(
                nodes=[], pageInfo=dict(hasNextPage=True, endCursor="c")
            ),
        )
        with patch(
            pull_many.__module__ + ".graphql",
            side_effect=[
                {"repository": {"p2": first, "r2": None}},
                {"repository": {"pullRequest": {"headRefOid": "new"}}},
            ],
        ):
            with self.assertRaisesRegex(Ineligible, "changed"):
                pull_many("owner/repo", [2])

    def test_predecessor_conflict_keeps_same_batch_and_failure_still_splits(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        module = Intake.__module__
        members = [[1, "a"], [2, "b"]]
        refs = {api.target: "base"}
        record = dict(
            members=members,
            remaining=[],
            tip="tip",
            started="2026-11-23T00:00:00+00:00",
        )
        pr = dict(
            id="P",
            number=3,
            state="OPEN",
            headRefOid="tip",
            baseRefName="main",
            isDraft=False,
            isInMergeQueue=False,
            reviewDecision=None,
            mergeStateStatus="CLEAN",
        )
        event = dict(id="removal1", reason="merge_conflict")
        timeline = {
            "repository": {"pullRequest": {"timelineItems": {"nodes": [event]}}}
        }
        with (
            patch.object(api, "batch_pr", return_value=pr),
            patch(module + ".aboard", return_value=({}, [])),
            patch(module + ".pull", return_value=(pr, None)),
            patch(module + ".graphql", return_value=timeline),
            patch(module + ".trusted_status", return_value={"state": "SUCCESS"}),
            patch(module + ".enqueue") as enqueue,
            patch.object(
                api,
                "queue_boundary",
                return_value={
                    "pullRequest": {"number": 4},
                    "headCommit": {"oid": "prior"},
                },
            ) as boundary,
            patch.object(api, "preview_conflict", return_value=True),
            patch.object(api, "plan_close") as close,
            patch.object(api, "record", return_value="next") as save,
            patch.object(api, "push") as push,
        ):
            self.assertFalse(api.advance(refs, "lock", record))
            close.assert_not_called()
            enqueue.assert_not_called()
            boundary.return_value = None
            self.assertTrue(api.advance(refs, "lock", record))
            persisted = save.call_args.args[0]
            push.assert_called_once_with([(api.active, "lock", "next")])
            self.assertFalse(api.advance(refs, "next", persisted))
            enqueue.assert_called_once_with("P", "tip")
            event["id"] = "removal2"
            self.assertTrue(api.advance(refs, "next", persisted))
            close.assert_called_once_with("next", persisted, members, [])
            event["reason"] = "failed_checks"
            api.advance(refs, "next", persisted)
            close.assert_called_with(
                "next", persisted, [], [[members[0]], [members[1]]]
            )

    def test_source_latency_uses_uninterrupted_trusted_success_before_merge(self):
        module = source_latency.__module__

        def row(time, state):
            return dict(
                created_at=f"2026-11-23T00:{time}Z",
                state=state,
                context="check",
                creator={"login": "github-actions[bot]"},
                target_url="https://github.com/owner/repo/actions/runs/123",
            )

        pr = dict(merged_at="2026-11-23T00:04:00Z", head={"sha": "pin"})
        rows = [
            row("05:00", "success"),
            row("03:30", "success"),
            row("02:00", "success"),
            row("01:59", "pending"),
            row("00:00", "success"),
        ]
        with patch(module + ".api", side_effect=[pr, rows, pr]):
            timing = source_latency("owner/repo", 1, "pin", "check", True)
            self.assertEqual(timing["trusted_green_to_merge_seconds"], 120)
            self.assertIs(timing["within_120_seconds"], True)
            self.assertIsNone(
                source_latency("owner/repo", 1, "another", "check", True)[
                    "within_120_seconds"
                ]
            )
        rows[1]["creator"] = {"login": "other"}
        with patch(module + ".api", side_effect=[pr, rows]):
            self.assertIsNone(
                source_latency("owner/repo", 1, "pin", "check", True)[
                    "trusted_green_at"
                ]
            )

    def test_queue_visits_keep_native_rejections_and_current_wait(self):
        def event(what, minute, **kwargs):
            return dict(
                __typename=what + "MergeQueueEvent",
                createdAt=f"2026-11-23T00:{minute}:00Z",
                **kwargs,
            )

        def page(events, more):
            return {
                "repository": {
                    "pullRequest": {
                        "isInMergeQueue": True,
                        "timelineItems": {
                            "nodes": events,
                            "pageInfo": {"hasNextPage": more, "endCursor": "cursor"},
                        },
                    }
                }
            }

        with patch(
            queue_visits.__module__ + ".graphql",
            side_effect=[
                page(
                    [
                        event("AddedTo", "00"),
                        event("RemovedFrom", "03", reason="merge_conflict"),
                    ],
                    True,
                ),
                page([event("AddedTo", "05")], False),
            ],
        ):
            visits = queue_visits("owner/repo", 2, None, "2026-11-23T00:09:00Z")
            self.assertEqual(
                [(v["seconds"], v["reason"]) for v in visits],
                [(180, "merge_conflict"), (240, "observed_open")],
            )

    def test_source_rules_apply_to_the_same_revision(self):
        repo, head, context = "owner/repo", "1" * 40, "trusted"
        pr = dict(
            state="OPEN",
            isDraft=False,
            baseRefName="main",
            headRefOid=head,
            headRefName="agent/topic",
            headRepository={"nameWithOwner": repo},
            isCrossRepository=False,
            unresolvedReview=False,
            reviewDecision="APPROVED",
            mergeStateStatus="CLEAN",
            isInMergeQueue=False,
            autoMergeRequest=None,
            commits={
                "nodes": [
                    {
                        "commit": {
                            "oid": head,
                            "status": {
                                "contexts": [
                                    {
                                        "context": context,
                                        "state": "SUCCESS",
                                        "creator": {"login": "github-actions"},
                                        "targetUrl": "https://github.com/owner/repo/actions/runs/42",
                                    }
                                ]
                            },
                        }
                    }
                ]
            },
        )
        self.assertIsNone(eligibility(repo, "main", pr, head, context))
        for change in [
            dict(isDraft=True),
            dict(isCrossRepository=True),
            dict(headRefOid="2" * 40),
            dict(reviewDecision="CHANGES_REQUESTED"),
            dict(unresolvedReview=True),
            dict(isInMergeQueue=True),
            dict(autoMergeRequest={"enabledAt": "then"}),
            dict(mergeStateStatus="BLOCKED"),
            dict(commits={"nodes": [{"commit": {"oid": head, "status": None}}]}),
        ]:
            with self.subTest(change=change):
                self.assertTrue(
                    eligibility(repo, "main", dict(pr, **change), head, context)
                )

    def test_manifest_reproduces_each_tree_in_the_pinned_chain(self):
        store = Mock()
        base, source, middle, second, tip = [c * 40 for c in "abcde"]
        store.out.return_value = f"{middle} {base} {source}\n{tip} {middle} {second}"
        tree = b"1" * 40
        store.objects.return_value = [
            b"tree "
            + tree
            + f"\n\nBatch PR #{n}\n\nPull-Request: #{n}\nPR-Author: dev\nPR-Head: {head}\n".encode()
            for n, head in [(3, source), (4, second)]
        ]
        ok = b"1\0" + tree + b"\0\0"
        for data in [
            ok + ok,
            b"1\0" + b"2" * 40 + b"\0\0" + ok,
            b"0\0" + tree + b"\0path\nwith-newline\0\0" + ok,
            ok,
            ok + ok + ok,
            (ok + ok)[:-1],
        ]:
            with self.subTest(data=data):
                store.run.return_value = Mock(stdout=data)
                if data == ok + ok:
                    self.assertEqual(
                        manifest(store, batch_name(base, tip), tip, base),
                        [(3, source), (4, second)],
                    )
                else:
                    with self.assertRaises(Ineligible):
                        manifest(store, batch_name(base, tip), tip, base)

    def test_release_cannot_remove_replaced_pins(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        refs = {
            api.active: "lock",
            "refs/heads/lit/ready/1": "new",
            "refs/heads/lit/ready/2": "b",
        }
        with patch.object(api, "push") as push:
            api.finish(refs, "lock", {}, [(1, "a"), (2, "b")])
            push.assert_called_once_with(
                [("refs/heads/lit/ready/2", "b", ""), (api.active, "lock", "")]
            )

    def test_failures_persist_the_split_before_closing(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        record = dict(members=[[1, "a"], [2, "b"]], remaining=[], tip="t")
        with (
            patch.object(api, "record", return_value="planned") as write,
            patch.object(api, "push") as push,
        ):
            api.plan_close("lock", record, [], [[[1, "a"]], [[2, "b"]]])
            self.assertEqual(
                write.call_args.args[0]["closing"]["pending"], [[[1, "a"]], [[2, "b"]]]
            )
            push.assert_called_once_with([(api.active, "lock", "planned")])

    def test_singleton_reuses_the_source_pr_and_recovers_an_existing_submission(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        record = dict(
            individual=True, members=[[12, "a"]], started="2026-11-23T00:00:00+00:00"
        )
        pr = dict(id="P", headRefOid="a", isInMergeQueue=False)
        prior = {"repository": {"pullRequest": {"timelineItems": {"nodes": []}}}}
        module = Intake.__module__
        with (
            patch(module + ".pull", return_value=(pr, "a")),
            patch(module + ".eligibility", return_value=None),
            patch(module + ".graphql", return_value=prior),
            patch(module + ".enqueue") as enqueue,
            patch.object(api, "finish") as finish,
            patch.object(api, "batch_pr") as wrapper,
        ):
            api.advance({}, "lock", record)
            enqueue.assert_called_once_with("P", "a")
            pr["isInMergeQueue"] = True
            api.advance({}, "lock", record)
            pr["isInMergeQueue"] = False
            prior["repository"]["pullRequest"]["timelineItems"]["nodes"] = [
                {"createdAt": "2026-11-23T00:10:00Z"}
            ]
            api.advance({}, "lock", record)
            self.assertEqual(enqueue.call_count, 1)
            self.assertEqual(finish.call_count, 3)
            wrapper.assert_not_called()

    def test_run_count_includes_retries_and_individual_duplicates(self):
        def run(n, attempts):
            return dict(
                id=n,
                head_branch=f"gh-readonly-queue/main/pr-{n}-" + "0" * 40,
                head_sha=str(n),
                html_url="https://example.org",
                conclusion="success",
                run_attempt=attempts,
            )

        rows = attempts([run(3, 2), run(1, 1), run(9, 5)], [1, 2], 3)
        self.assertEqual(sum(r["attempts"] for r in rows), 3)


class RejectionTests(unittest.TestCase):
    """A source proven red at one head stays out of batches until it is pushed again."""

    HEAD, TIP = "a" * 40, "f" * 40

    def advance(self, members, blame=None):
        from contextlib import ExitStack

        api = Intake("owner/repo", "main", "trusted", Mock())
        module = Intake.__module__
        record = dict(members=members, remaining=[], tip=self.TIP, started="2026-11-23T00:00:00+00:00")
        pr = dict(
            id="P", number=9, state="OPEN", headRefOid=self.TIP, baseRefName="main", isDraft=False,
            isInMergeQueue=False, reviewDecision=None, mergeStateStatus="CLEAN",
        )
        removal = dict(id="r1", reason="failed_checks")
        timeline = {"repository": {"pullRequest": {"timelineItems": {"nodes": [removal]}}}}
        with ExitStack() as stack:
            stack.enter_context(patch.object(api, "batch_pr", return_value=pr))
            stack.enter_context(patch(module + ".aboard", return_value=({}, [])))
            stack.enter_context(patch(module + ".pull", return_value=(pr, None)))
            stack.enter_context(patch(module + ".graphql", return_value=timeline))
            stack.enter_context(patch(module + ".trusted_status", return_value={"state": "FAILURE"}))
            close = stack.enter_context(patch.object(api, "plan_close"))
            stack.enter_context(patch.object(api, "failed_reads", return_value={"t.test": {}}))
            self.notify = stack.enter_context(patch.object(api, "return_to_authors"))
            if blame:
                stack.enter_context(patch.object(api, "blame", return_value=blame))
            self.assertTrue(api.advance({api.target: "base"}, "lock", record))
        return api, record, close

    def test_single_member_failure_plans_a_rejection_that_finish_pushes_with_the_pin_drop(self):
        member = [4, self.HEAD]
        api, record, close = self.advance([member])
        close.assert_called_once()
        self.assertEqual(close.call_args.args[2:], ([member], []))
        self.assertEqual(close.call_args.kwargs, dict(reject=[member]))
        # The red source goes back to its author, naming the red check and the failing test.
        self.notify.assert_called_once_with(9, record, [member], "trusted", ["t.test"])
        refs = {api.active: "lock", "refs/heads/lit/ready/4": self.HEAD}
        with patch.object(api, "push") as push:
            api.finish(refs, "lock", record, [member], [], [member])
        push.assert_called_once_with(
            [
                ("refs/heads/lit/ready/4", self.HEAD, ""),
                ("refs/heads/lit/rejected/4", "", self.HEAD),
                (api.active, "lock", ""),
            ]
        )

    def test_blame_ejection_rejects_only_the_ejected_member(self):
        members = [[1, "b" * 40], [2, self.HEAD]]
        _, record, close = self.advance(members, blame=([members[1]], [[members[0]]], "blame names #2", ["x"]))
        self.assertEqual(close.call_args.kwargs, dict(reject=[members[1]]))
        self.notify.assert_called_once_with(9, record, [members[1]], "trusted", ["x"])

    def test_a_split_that_ejects_nobody_rejects_nothing(self):
        members = [[1, "b" * 40], [2, self.HEAD]]
        _, _, close = self.advance(members, blame=([], [[members[0]], [members[1]]], "halving", []))
        self.assertEqual(close.call_args.kwargs, {})
        self.assertEqual(self.notify.call_args.args[2], [])

    def register(self, refs, heads):
        api = Intake("owner/repo", "main", "trusted", Mock())
        api.repo.run.return_value.returncode = 1  # The previous rejected head is still outside main.
        module = Intake.__module__
        prs = {n: (dict(headRefOid=head), None) for n, head in heads.items()}
        out = []
        with (
            patch.object(api, "refs", return_value={api.target: "a" * 40, **refs}),
            patch(module + ".pull_many", return_value=prs),
            patch(module + ".eligibility", return_value=None),
            patch.object(api, "fetch_commits") as fetch,
            patch.object(api, "push") as push,
            patch(module + ".github.rest") as self.rest,
            patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])),
        ):
            api.register(list(heads))
        return push, fetch, out

    def test_register_skips_a_rejected_head_but_still_pins_healthy_prs(self):
        refs = {"refs/heads/lit/rejected/1": self.HEAD}
        push, _, out = self.register(refs, {1: self.HEAD, 2: "c" * 40})
        push.assert_called_once_with([("refs/heads/lit/ready/2", "", "c" * 40)])
        self.assertEqual(out, [f"#1 failed checks alone at {self.HEAD[:12]}; waiting for a new push"])

    def test_register_with_only_rejected_heads_has_nothing_new_to_pin(self):
        with self.assertRaises(Ineligible):
            self.register({"refs/heads/lit/rejected/1": self.HEAD}, {1: self.HEAD})

    def test_a_new_head_is_admitted_and_its_stale_rejection_is_deleted(self):
        new = "d" * 40
        push, fetch, out = self.register({"refs/heads/lit/rejected/1": self.HEAD}, {1: new})
        push.assert_called_once_with(
            [(f"refs/heads/lit/prior-rejections/{self.HEAD}", "", self.HEAD),
             ("refs/heads/lit/rejected/1", self.HEAD, ""), ("refs/heads/lit/ready/1", "", new)]
        )
        self.assertEqual(list(fetch.call_args.args[0]), [self.HEAD, new])
        # The new push takes the PR back: the label lit put on it comes off.
        self.rest.assert_called_once_with("DELETE", "repos/owner/repo/issues/1/labels/lit-returned")
        self.assertEqual(out, [f"Took #1 back at {new[:12]}."])


class UnknownMergeStateTests(unittest.TestCase):
    """GitHub answers UNKNOWN for a while after the branch moves, while it recomputes mergeability."""

    HEAD = "a" * 40
    WAITING = "GitHub is still working out whether #1 can merge; reading them again in 5s."
    HELD = "Hold #1: source review or branch requirements are incomplete (UNKNOWN)"

    def source(self, merge, check):
        status = dict(context="trusted", state=check, creator=dict(login="github-actions"),
                      targetUrl="https://github.com/owner/repo/actions/runs/1")
        return dict(state="OPEN", isDraft=False, isCrossRepository=False, headRefOid=self.HEAD, headRefName="topic",
                    baseRefName="main", mergeStateStatus=merge, reviewDecision=None, isInMergeQueue=False,
                    autoMergeRequest=None, unresolvedReview=False, headRepository=dict(nameWithOwner="owner/repo"),
                    commits=dict(nodes=[dict(commit=dict(oid=self.HEAD, status=dict(contexts=[status])))]))

    def register(self, states, check="SUCCESS"):
        api = Intake("owner/repo", "main", "trusted", Mock())
        reads = [{1: (self.source(state, check), None)} for state in states]
        out = []
        with (
            patch.object(api, "refs", return_value={api.target: "c" * 40}),
            patch(Intake.__module__ + ".pull_many", side_effect=reads[:1]),
            patch(pull_many.__module__ + ".pull_many", side_effect=reads[1:]) as again,
            patch.object(api, "fetch_commits"),
            patch.object(api, "push") as push,
            patch(pull_many.__module__ + ".time.sleep") as sleep,
            patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])),
        ):
            try:
                api.register([1])
            except Ineligible:
                pass
        self.assertEqual(again.call_args_list, [call("owner/repo", [1])] * (len(states) - 1))
        self.assertEqual(sleep.call_args_list, [call(5)] * (len(states) - 1))
        return push, out

    def test_a_source_unknown_twice_is_read_again_and_pinned(self):
        push, out = self.register(["UNKNOWN", "UNKNOWN", "CLEAN"])
        push.assert_called_once_with([("refs/heads/lit/ready/1", "", self.HEAD)])
        self.assertEqual(out, [self.WAITING] * 2)

    def test_a_source_still_unknown_after_the_bounded_reads_is_held(self):
        push, out = self.register(["UNKNOWN"] * 7)
        push.assert_not_called()
        self.assertEqual(out, [self.WAITING] * 6 + [self.HELD])

    def test_a_source_whose_check_is_still_running_is_not_waited_for(self):
        push, out = self.register(["UNKNOWN"], check="PENDING")
        push.assert_not_called()
        self.assertEqual(out, [self.HELD])

    def test_nothing_unknown_means_no_extra_read_and_no_pause(self):
        push, out = self.register(["CLEAN"])
        push.assert_called_once()
        self.assertEqual(out, [])


class OvertakeLossTests(unittest.TestCase):
    """The line a proven PR gets while it waits; parity holds the binary to the same words."""

    def overtake(self, aboard):
        api = Intake("owner/repo", "main", "trusted", Mock(), direct_context="full", exact=True)
        api.repo.run.return_value.returncode = 0
        record = dict(tip="b" * 40, members=[[n, "c" * 40] for n in aboard], remaining=[],
                      started=(datetime.now(timezone.utc) - timedelta(minutes=30)).isoformat())
        out = []
        module = Intake.__module__
        with (
            patch.object(api, "pinned_ready", return_value=[(2, "a" * 40)]),
            patch.object(api, "fetch_commits"),
            patch.object(api, "holds_group") as holds,
            patch(module + ".pull_many", return_value={2: ({}, "a" * 40)}),
            patch(module + ".eligibility", return_value=None),
            patch(module + ".trusted_status", return_value=dict(state="SUCCESS")),
            patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])),
        ):
            self.assertIs(api.overtake({api.target: "d" * 40}, "lock", record), False)
        holds.assert_not_called()
        return out

    def test_a_waiting_pr_is_told_how_much_it_would_throw_away(self):
        for aboard, others in (([1], "1 other PR"), ([1, 3], "2 other PRs")):
            [line] = self.overtake(aboard)
            self.assertRegex(line, "^#2 passed its full on main's tip but waits: batch bbbbbbbbbbbb has "
                             + others + r" aboard and has flown \d+s, and landing directly would start them over\.$")


class FreshenLineTests(unittest.TestCase):
    """The lines for PRs left behind; parity holds the binary to the same words."""

    def freshen(self, states, flight=None, pinned=()):
        api = Intake("owner/repo", "main", "trusted", Mock(), direct_context="full", exact=True)
        api.repo.run.return_value.returncode = 1
        prs = {n: (dict(state="OPEN", isDraft=False, baseRefName="main", isCrossRepository=False,
                        headRefOid=str(n) * 40, headRepository=dict(nameWithOwner="owner/repo"),
                        mergeStateStatus=state), None) for n, state in enumerate(states, 1)}
        out = []
        module = Intake.__module__
        refs = {api.target: "d" * 40, api.active: "lock",
                **{f"refs/heads/lit/ready/{n}": str(n) * 40 for n in pinned}}
        with (
            patch.object(api, "refs", return_value=refs),
            patch.object(api, "state", return_value=dict(tip=flight) if flight else {}),
            patch.object(api, "fetch_commits"),
            patch(module + ".pull_many", return_value=prs),
            patch(module + ".trusted_status", return_value=None),
            patch(module + ".github.rest") as rest,
            patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])),
        ):
            api.bring_up_to_date(list(prs))
        return rest.call_count, out

    def test_prs_sharing_a_batch_get_one_line_and_a_conflict_still_gets_its_own(self):
        self.assertEqual(self.freshen(["BLOCKED", "DIRTY", "BLOCKED"]), (0, [
            "Left #2 behind main: it conflicts with main, so GitHub cannot update it.",
            "Left #1, #3 behind main: they share a batch, which tests them on main."]))
        self.assertEqual(self.freshen(["BLOCKED", "BLOCKED"], pinned=[2]), (0, [
            "Left #1 behind main: it shares a batch, which tests it on main."]))

    def test_a_pr_in_conflict_is_not_company(self):
        self.assertEqual(self.freshen(["BLOCKED", "DIRTY"]), (1, [
            "Brought #1 up to date with main at dddddddddddd: its trusted now runs on the tree that would land.",
            "Left #2 behind main: it conflicts with main, so GitHub cannot update it."]))

    def test_a_lone_pr_is_told_which_batch_is_in_the_air(self):
        self.assertEqual(self.freshen(["BLOCKED"], flight="b" * 40), (0, [
            "Left #1 behind main: batch bbbbbbbbbbbb is in the air, so it cannot land alone."]))
        self.assertEqual(self.freshen(["BLOCKED"])[0], 1)


class ReturnTests(unittest.TestCase):
    """A rejected source goes back to its author with what failed, against which main commit."""

    def test_the_note_names_the_main_commit_check_and_tests(self):
        from concurrent_merge.intake import returned_note

        tests = [f"t{i}" for i in range(12)]
        note = returned_note(5, "b" * 40, "a" * 40, "suite", tests)
        self.assertIn(f"- Main commit it failed against: `{'b' * 40}`\n", note)
        self.assertIn(f"- This PR's head: `{'a' * 40}`\n", note)
        self.assertIn("- Failed check: `suite`\n", note)
        self.assertIn("`t9` and 2 more\n", note)
        self.assertNotIn("`t10`", note)
        bare = returned_note(5, "b" * 40, "a" * 40, None, [])
        self.assertIn("- Failed check: a required check; see the batch's checks\n", bare)
        self.assertIn("- Failing tests: lit found no test receipts; see the batch's checks\n", bare)

    def test_each_rejected_source_gets_one_comment_and_the_label(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        out = []
        with (
            patch(Intake.__module__ + ".github.rest") as rest,
            patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])),
        ):
            api.return_to_authors(7, dict(base="b" * 40), [[3, "a" * 40]], "suite", ["t"])
        self.assertEqual([c.args[:2] for c in rest.call_args_list],
                         [("POST", "repos/owner/repo/issues/3/comments"), ("POST", "repos/owner/repo/issues/3/labels")])
        self.assertEqual(rest.call_args.kwargs, dict(body=dict(labels=["lit-returned"])))
        self.assertEqual(out, ["Returned #3 to its author with the lit-returned label."])

    def test_a_refused_notice_leaves_the_rejection_in_place(self):
        from concurrent_merge import github

        api = Intake("owner/repo", "main", "trusted", Mock())
        out = []
        with (
            patch(Intake.__module__ + ".github.rest", side_effect=github.GitHubError("GitHub 403")),
            patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])),
        ):
            api.return_to_authors(7, dict(base="b" * 40), [[3, "a" * 40]], None, [])
        self.assertEqual(out, ["Could not return #3 to its author; its rejection still holds."])


class BatcherTests(unittest.TestCase):
    def test_tick_pins_labelled_prs_and_drains_without_waiting(self):
        intake = Intake("owner/repo", "main", "trusted", Mock())
        rows = [{"number": 4, "pull_request": {}}, {"number": 5}, {"number": 7, "pull_request": {}}]
        with (
            patch("concurrent_merge.intake.github.rest_pages", return_value=iter(rows)) as pages,
            patch.object(intake, "take_over") as take_over,
            patch.object(intake, "release_unlabelled") as release,
            patch.object(intake, "register") as register,
            patch.object(intake, "drain") as drain,
        ):
            intake.tick("lit-ready")
        take_over.assert_called_once_with([4, 7], "lit-ready")
        self.assertEqual(pages.call_args.args[0], "repos/owner/repo/issues")
        self.assertEqual(pages.call_args.args[1]["labels"], "lit-ready")
        register.assert_called_once_with([4, 7])  # #5 is an issue, not a PR
        release.assert_called_once_with([4, 7], "lit-ready")
        drain.assert_called_once_with(wait=False)

    def test_failed_withdrawal_stops_the_tick_before_admission(self):
        intake = Intake("owner/repo", "main", "trusted", Mock())
        with (
            patch.object(intake, "labelled", return_value=[]),
            patch.object(intake, "release_unlabelled", side_effect=RuntimeError("lease changed")),
            patch.object(intake, "drain") as drain,
        ):
            with self.assertRaisesRegex(RuntimeError, "lease changed"):
                intake.tick("lit-ready")
        drain.assert_not_called()

    def test_another_label_cannot_withdraw_a_flight(self):
        intake = Intake("owner/repo", "main", "trusted", Mock())
        with (
            patch.object(intake, "refs", return_value={intake.active: "lock"}),
            patch.object(intake, "state", return_value=dict(members=[[1, "a" * 40]], ready_label="ship")),
            patch.object(intake, "push") as push,
        ):
            with self.assertRaisesRegex(Ineligible, "original readiness label"):
                intake.release_unlabelled([], "lit-ready")
        push.assert_not_called()

    def test_tick_still_resumes_the_intake_when_nothing_new_is_ready(self):
        intake = Intake("owner/repo", "main", "trusted", Mock())
        with (
            patch("concurrent_merge.intake.github.rest_pages", return_value=iter([{"number": 4, "pull_request": {}}])),
            patch.object(intake, "take_over"),
            patch.object(intake, "release_unlabelled"),
            patch.object(intake, "register", side_effect=Ineligible("None ready")),
            patch.object(intake, "drain") as drain,
        ):
            intake.tick("lit-ready")
        drain.assert_called_once_with(wait=False)

    def test_take_over_turns_off_auto_merge_only_where_github_has_not_queued_yet(self):
        intake = Intake("owner/repo", "main", "trusted", Mock())
        base = dict(
            id="node",
            state="OPEN",
            baseRefName="main",
            isCrossRepository=False,
            headRepository={"nameWithOwner": "owner/repo"},
            isInMergeQueue=False,
            autoMergeRequest={"enabledAt": "then"},
        )
        sources = {
            1: (dict(base, id="armed"), None),
            2: (dict(base, id="queued", isInMergeQueue=True), None),
            3: (dict(base, id="plain", autoMergeRequest=None), None),
            4: (dict(base, id="fork", isCrossRepository=True, headRepository={"nameWithOwner": "x/y"}), None),
            5: (dict(base, id="other", baseRefName="release"), None),
            6: (dict(base, id="closed", state="CLOSED"), None),
            7: (None, None),
        }
        with (
            patch("concurrent_merge.intake.pull_many", return_value=sources),
            patch("concurrent_merge.intake.graphql") as mutation,
            patch("concurrent_merge.intake.github.rest") as rest,
        ):
            intake.take_over(list(sources), "lit-ready")
        mutation.assert_called_once()
        self.assertIn("disablePullRequestAutoMerge", mutation.call_args.args[0])
        self.assertEqual(mutation.call_args.args[1], dict(pr="armed"))
        rest.assert_called_once()
        self.assertEqual(rest.call_args.args[:2], ("POST", "repos/owner/repo/issues/1/comments"))
        self.assertIn("lit-ready", rest.call_args.kwargs["body"]["body"])

    def test_drain_without_waiting_returns_while_a_batch_is_checked(self):
        intake = Intake("owner/repo", "main", "trusted", Mock())
        refs = {intake.target: "a" * 40, intake.active: "b" * 40}
        with (
            patch.object(intake, "refs", return_value=refs),
            patch.object(intake, "state", return_value={"tip": "c" * 40}),
            patch.object(intake, "advance", return_value=False) as advance,
            patch("concurrent_merge.intake.time.sleep") as sleep,
        ):
            intake.drain(wait=False)
        advance.assert_called_once()
        sleep.assert_not_called()

    def test_drain_without_waiting_returns_while_originals_are_queued(self):
        intake = Intake("owner/repo", "main", "trusted", Mock(), original_prs_only=True)
        refs = {intake.target: "a" * 40, intake.active: "b" * 40}
        with (
            patch.object(intake, "refs", return_value=refs),
            patch.object(intake, "state", return_value={"originals": [[1, "c" * 40, "t"]]}),
            patch.object(intake, "drain_originals", return_value="waiting") as originals,
            patch("concurrent_merge.intake.time.sleep") as sleep,
        ):
            intake.drain(wait=False)
        originals.assert_called_once()
        sleep.assert_not_called()

    def test_waiting_drain_still_sleeps_and_retries(self):
        intake = Intake("owner/repo", "main", "trusted", Mock())
        refs = {intake.target: "a" * 40, intake.active: "b" * 40}
        with (
            patch.object(intake, "refs", return_value=refs),
            patch.object(intake, "state", side_effect=[{"tip": "c" * 40}, {}]),
            patch.object(intake, "advance", return_value=False),
            patch.object(intake, "assemble", return_value=None),
            patch("concurrent_merge.intake.time.sleep") as sleep,
        ):
            intake.drain()
        sleep.assert_called_once_with(30)


class IntakeCommandTests(unittest.TestCase):
    def test_cli_hands_the_intake_its_own_options_and_action(self):
        from concurrent_merge.cli import main

        argv = ["concurrent-merge", "intake", "owner/repo", "--branch", "dev", "--context", "CI / tests",
                "--repo-dir", "/tmp/lit", "tick", "--label", "lit-ready"]
        with patch("sys.argv", argv), patch("concurrent_merge.intake.main") as intake_main:
            self.assertEqual(main(), 0)
        intake_main.assert_called_once_with(
            ["--repo-dir", "/tmp/lit", "tick", "--label", "lit-ready"],
            repository="owner/repo", branch="dev", context="CI / tests", original_prs_only=False,
            max_batch=None, direct_context=None, boarding_window=0, flight_board=True,
            flight_notes=False, stack_depth=0, direct_drift="files",
        )

    def test_cli_reads_the_boarding_window_the_flight_board_and_flight_notes(self):
        from concurrent_merge.cli import main

        for extra, expected in (
            ([], (0, True, False)), (["--boarding-window", "0"], (0, True, False)),
            (["--boarding-window", "5", "--flight-notes"], (5, True, True)),
            (["--boarding-window", "1440", "--no-flight-board"], (1440, False, False)),
        ):
            argv = ["concurrent-merge", "intake", "owner/repo", "--context", "c", *extra, "tick"]
            with patch("sys.argv", argv), patch("concurrent_merge.intake.main") as intake_main:
                self.assertEqual(main(), 0)
            kwargs = intake_main.call_args.kwargs
            self.assertEqual((kwargs["boarding_window"], kwargs["flight_board"], kwargs["flight_notes"]), expected)
        for bad in ("-1", "05", "soon", "1.5", "1441"):
            argv = ["concurrent-merge", "intake", "owner/repo", "--context", "c", "--boarding-window", bad, "tick"]
            with patch("sys.argv", argv), patch("sys.stderr"), self.assertRaises(SystemExit):
                main()

    def test_cli_reads_max_batch_as_auto_or_a_number(self):
        from concurrent_merge.cli import main

        for value, expected in (("auto", "auto"), ("12", 12)):
            argv = ["concurrent-merge", "intake", "owner/repo", "--context", "CI / tests",
                    "--max-batch", value, "tick"]
            with patch("sys.argv", argv), patch("concurrent_merge.intake.main") as intake_main:
                self.assertEqual(main(), 0)
            self.assertEqual(intake_main.call_args.kwargs["max_batch"], expected)
        argv = ["concurrent-merge", "intake", "owner/repo", "--context", "c", "--max-batch", "0", "tick"]
        with patch("sys.argv", argv), patch("sys.stderr"), self.assertRaises(SystemExit):
            main()
