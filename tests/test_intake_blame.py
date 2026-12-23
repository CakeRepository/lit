"""A failed batch sends back only what its failing tests could have seen; one source is a batch too."""

import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

from concurrent_merge.engine import Repo
from concurrent_merge.github import GitHubError
from concurrent_merge.intake import (
    Intake, decided, direct_overlap, member_changes, refusal, queue_runs, run_receipts, split_failed,
)

MEMBERS = [[1, "a"], [2, "b"], [3, "c"], [4, "d"]]
CHANGES = {"1": {"web/a.ts"}, "2": {"web/b.ts"}, "3": {"psa/c.sql"}, "4": {"docs/d.md"}}


class SplitTests(unittest.TestCase):
    def test_one_suspect_goes_back_and_the_rest_board_the_next_batch(self):
        failed = {"web/a.test.ts": dict(tracked=["web/a.ts", "web/shared.ts"])}
        remove, pending, why = split_failed(MEMBERS, [[[9, "z"]]], failed, CHANGES)
        self.assertEqual(remove, [[1, "a"]])
        # Cleared sources leave isolation; only an earlier failure's group still waits.
        self.assertEqual(pending, [[[9, "z"]]])
        self.assertEqual(why, "blame names #1; clears #2, #3, #4 for the next batch")
        self.assertEqual(decided(MEMBERS, pending), 4)

    def test_every_source_a_failing_file_alone_could_see_goes_back_in_one_round(self):
        failed = {"t1": dict(tracked=["web/a.ts"]), "t2": dict(tracked=["web/b.ts"])}
        remove, pending, why = split_failed(MEMBERS, [], failed, CHANGES)
        self.assertEqual(remove, [[1, "a"], [2, "b"]])
        self.assertEqual(pending, [])
        self.assertIn("blame names #1, #2", why)

    def test_sources_still_in_doubt_are_halved_and_the_cleared_board_the_next_batch(self):
        failed = {"t1": dict(tracked=["web/a.ts", "web/b.ts"])}
        remove, pending, why = split_failed(MEMBERS, [[[9, "z"]]], failed, CHANGES)
        self.assertEqual(remove, [])
        self.assertEqual(pending, [[[1, "a"]], [[2, "b"]], [[9, "z"]]])
        self.assertEqual(why, "blame suspects #1, #2; clears #3, #4 for the next batch")
        self.assertEqual(decided(MEMBERS, pending), 2)

    def test_a_certain_source_goes_back_while_the_doubtful_are_halved(self):
        failed = {"t1": dict(tracked=["docs/d.md"]), "t2": dict(tracked=["web/a.ts", "web/b.ts"])}
        remove, pending, _ = split_failed(MEMBERS, [], failed, CHANGES)
        self.assertEqual(remove, [[4, "d"]])
        self.assertEqual(pending, [[[1, "a"]], [[2, "b"]]])

    def test_a_source_sent_back_pools_the_groups_earlier_failures_left(self):
        failed = {"t": dict(tracked=["web/a.ts"])}
        earlier = [[[9, "z"]], [[8, "y"], [7, "x"]], [[9, "z"], [6, "w"]]]
        _, pending, _ = split_failed(MEMBERS, earlier, failed, CHANGES)
        self.assertEqual(pending, [[[9, "z"], [8, "y"], [7, "x"], [6, "w"]]])
        _, pending, _ = split_failed(MEMBERS, earlier, failed, CHANGES, limit=3)
        self.assertEqual(pending, [[[9, "z"], [8, "y"], [7, "x"]], [[6, "w"]]])
        # Without anyone sent back, nothing says the cause left: the groups stay apart.
        doubtful = {"t": dict(tracked=["web/a.ts", "web/b.ts"])}
        self.assertEqual(split_failed(MEMBERS, earlier, doubtful, CHANGES)[1][2:], earlier)

    def test_listing_a_directory_sees_a_file_added_under_it(self):
        failed = {"t": dict(tracked=[], listings=["psa"])}
        remove, _, _ = split_failed(MEMBERS, [], failed, CHANGES)
        self.assertEqual(remove, [[3, "c"]])

    def test_without_receipts_or_with_an_unexplained_failure_the_batch_is_halved(self):
        halves = [[[1, "a"], [2, "b"]], [[3, "c"], [4, "d"]]]
        self.assertEqual(split_failed(MEMBERS, [], {}, CHANGES)[:2], ([], halves))
        self.assertEqual(split_failed(MEMBERS, [], {"t": dict(tracked=["x"])}, None)[:2], ([], halves))
        unexplained = {"t": dict(tracked=["elsewhere.ts"])}
        self.assertEqual(split_failed(MEMBERS, [], unexplained, CHANGES)[:2], ([], halves))

    def test_an_incomplete_trace_suspects_everyone(self):
        failed = {"t": dict(tracked=["web/a.ts"], incomplete=["exec"])}
        remove, pending, _ = split_failed(MEMBERS, [], failed, CHANGES)
        self.assertEqual(remove, [])
        self.assertEqual(sum(len(g) for g in pending), 4)


class ChainTests(unittest.TestCase):
    def test_each_member_is_blamed_for_its_own_step_of_the_chain(self):
        with tempfile.TemporaryDirectory() as d:
            run = lambda *a: subprocess.run(["git", "-C", d, *a], check=True, capture_output=True, text=True).stdout.strip()
            run("init", "-q", "-b", "main")
            run("config", "user.email", "t@example.com")
            run("config", "user.name", "t")
            Path(d, "base.txt").write_text("base\n")
            run("add", ".")
            run("commit", "-qm", "base")
            base = run("rev-parse", "HEAD")
            heads = []
            for name in ("one", "two"):
                run("checkout", "-q", "-b", name, base)
                Path(d, f"{name}.txt").write_text(name + "\n")
                run("add", ".")
                run("commit", "-qm", name)
                heads.append(run("rev-parse", "HEAD"))
            run("checkout", "-q", "--detach", base)
            for h in heads:
                run("merge", "-q", "--no-ff", "-m", "merge", h)
            tip = run("rev-parse", "HEAD")
            record = dict(base=base, tip=tip, members=[[11, heads[0]], [12, heads[1]]])
            self.assertEqual(member_changes(Repo(d), record), {"11": {"one.txt"}, "12": {"two.txt"}})
            self.assertIsNone(member_changes(Repo(d), dict(record, members=[[11, heads[0]]])))


class ReceiptTests(unittest.TestCase):
    def test_job_order_cannot_hide_a_failure_or_an_unexplained_read(self):
        def collect(*observations):
            def download(repository, run_id, directory, patterns):
                for pos, path in enumerate(observations):
                    row = dict(job="suite", failed_reads={"same.test": dict(tracked=[path])})
                    (Path(directory) / f"{pos}.json").write_text(json.dumps(row))

            with tempfile.TemporaryDirectory() as d, patch("concurrent_merge.github.download_artifacts", side_effect=download):
                failed = run_receipts("o/r", "42", d)
            self.assertEqual(list(failed), ["same.test"])
            return split_failed(MEMBERS, [], failed, CHANGES)

        a, b = "web/a.ts", "web/b.ts"
        self.assertEqual(collect(a, b), collect(b, a, b))
        self.assertEqual(collect(a, b)[:2], (MEMBERS[:2], []))
        self.assertEqual(collect("other", a)[:2], ([], [MEMBERS[:2], MEMBERS[2:]]))

    def test_failed_reads_come_from_receipts_among_the_run_artifacts(self):
        def download(repository, run_id, directory, patterns):
            out = Path(directory)
            (out / "validation-timings-1-portal" / "portal-shards").mkdir(parents=True)
            receipt = dict(job="portal", failed_reads={"a.test.ts": dict(tracked=["a.ts"])})
            (out / "validation-timings-1-portal" / "portal-shards" / "lit-shard-1.json").write_text(json.dumps(receipt))
            (out / "validation-timings-1-portal" / "timings.json").write_text(json.dumps(dict(seconds=3)))
            return ""

        with tempfile.TemporaryDirectory() as d, patch("concurrent_merge.github.download_artifacts", side_effect=download) as gh:
            self.assertEqual(run_receipts("o/r", "42", d), {"a.test.ts": dict(tracked=["a.ts"])})
            self.assertIn("validation-timings-*", gh.call_args.args[3])

    def test_a_run_without_artifacts_gives_no_receipts(self):
        error = GitHubError("no artifact matches the given patterns")
        with tempfile.TemporaryDirectory() as d, patch("concurrent_merge.github.download_artifacts", side_effect=error):
            self.assertEqual(run_receipts("o/r", "42", d), {})


class QueueRunTests(unittest.TestCase):
    def test_receipts_come_from_the_newest_merge_group_of_the_batch(self):
        rows = [
            dict(id=7, head_branch="gh-readonly-queue/main/pr-12-aaa", head_sha="old", status="completed", created_at="2026-01-01T10:00:00Z"),
            dict(id=9, head_branch="gh-readonly-queue/main/pr-12-bbb", head_sha="new", status="completed", created_at="2026-01-01T11:00:00Z"),
            dict(id=8, head_branch="gh-readonly-queue/main/pr-12-bbb", head_sha="new", status="completed", created_at="2026-01-01T11:00:00Z"),
            dict(id=10, head_branch="gh-readonly-queue/main/pr-12-bbb", head_sha="new", status="in_progress", created_at="2026-01-01T11:00:00Z"),
            dict(id=11, head_branch="gh-readonly-queue/main/pr-120-ccc", head_sha="x", status="completed", created_at="2026-01-01T12:00:00Z"),
            dict(id=12, head_branch="gh-readonly-queue/dev/pr-12-ddd", head_sha="y", status="completed", created_at="2026-01-01T12:00:00Z"),
        ]
        self.assertEqual(queue_runs(rows, "main", 12), ["8", "9"])
        self.assertEqual(queue_runs(rows, "main", 13), [])


class DirectTests(unittest.TestCase):
    def test_disjoint_members_land_and_any_shared_file_goes_to_the_queue(self):
        clean = [(1, ["web/a.ts"], ["docs/x.md"], ["docs/x.md", "psa/b.sql"]), (2, ["psa/b.sql"], [], ["web/a.ts"])]
        self.assertIsNone(direct_overlap("main", clean, ["web/a.ts", "psa/b.sql"]))
        shared = [clean[0], (2, ["psa/b.sql", "web/a.ts"], [], ["web/a.ts"])]
        self.assertEqual(direct_overlap("main", shared, []), "#1 and #2 both changed web/a.ts")
        drift = [(1, ["web/a.ts"], ["web/a.ts"], []), clean[1]]
        self.assertEqual(direct_overlap("main", drift, []), "#1 and main both changed web/a.ts")
        lost = [clean[0], (2, ["psa/b.sql"], [], ["psa/b.sql"])]
        self.assertEqual(direct_overlap("main", lost, []), "the batch does not keep #2's psa/b.sql")
        self.assertEqual(direct_overlap("main", clean, ["web/a.ts", "ci.yml"]), "the batch changes ci.yml outside its PRs")


class RefusalTests(unittest.TestCase):
    def test_a_refusal_names_what_the_remote_said(self):
        said = ("git push: remote: \nremote: error: GH013: Repository rule violations found for refs/heads/main.\n"
                " ! [remote rejected] main -> main (push declined due to repository rule violations)\n"
                "error: failed to push some refs to 'x'")
        self.assertEqual(refusal(said), "error: GH013: Repository rule violations found for refs/heads/main.")
        self.assertEqual(refusal("git push: ! [rejected] main -> main (stale info)\nerror: failed"),
                         "! [rejected] main -> main (stale info)")


class SingletonTests(unittest.TestCase):
    def test_one_source_gets_its_own_batch_branch(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        module = Intake.__module__
        base, tip = "b" * 40, "c" * 40
        with (
            patch(module + ".manifest", return_value=[[7, "a" * 40]]),
            patch(module + ".verify_sources", return_value="2026-11-24T00:00:00+00:00"),
            patch.object(api, "fetch_commits"),
            patch.object(api, "record", return_value="lock") as write,
            patch.object(api, "push") as push,
        ):
            api.claim({api.target: base}, base, tip)
        self.assertNotIn("individual", write.call_args.args[0])
        branches = [e[0] for e in push.call_args.args[0]]
        self.assertIn("refs/heads/codex/ci/lit-v1/" + base + "/" + tip, branches)


if __name__ == "__main__":
    unittest.main()
