"""Races with another coordinator, GitHub's UNKNOWN merge state, and a batch that goes around once."""
from contextlib import ExitStack
import unittest
from unittest.mock import Mock, call, patch

from concurrent_merge import intake_guard
from concurrent_merge.intake import LEASE_RACES, Intake
from concurrent_merge.intake_guard import Ineligible, verify_sources

MODULE = Intake.__module__
STALE = (
    "git push: To https://github.com/owner/repo.git\n"
    " ! [rejected]        abc -> lit/active/main (stale info)\n"
    "error: failed to push some refs to 'https://github.com/owner/repo.git'"
)
LOCKED = "git push: remote: error: cannot lock ref 'refs/heads/lit/ready/1': is at a but expected b"


class LeaseRaceTests(unittest.TestCase):
    """Another coordinator (the batcher, or a second `ready`) moved an intake ref first."""

    def register(self, refs, push):
        api = Intake("owner/repo", "main", "trusted", Mock())
        prs = {1: (dict(headRefOid="a" * 40), None), 2: (dict(headRefOid="b" * 40), None)}
        out = []
        with (
            patch.object(api, "refs", side_effect=refs),
            patch(MODULE + ".pull_many", return_value=prs),
            patch(MODULE + ".eligibility", return_value=None),
            patch.object(api, "fetch_commits"),
            patch.object(api, "push", side_effect=push) as pushed,
            patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])),
        ):
            api.register([1, 2])
        return pushed, out

    def test_ready_rereads_the_pins_when_the_batcher_pinned_first(self):
        target = {"refs/heads/main": "c" * 40}
        # The batcher pinned #1 between our read and our push.
        refs = [dict(target), dict(target, **{"refs/heads/lit/ready/1": "a" * 40})]
        pushed, out = self.register(refs, [RuntimeError(STALE), None])
        self.assertEqual(pushed.call_args_list, [
            call([("refs/heads/lit/ready/1", "", "a" * 40), ("refs/heads/lit/ready/2", "", "b" * 40)]),
            call([("refs/heads/lit/ready/2", "", "b" * 40)]),
        ])
        self.assertIn("Another coordinator moved the intake refs first; reading them again: "
                      "! [rejected]        abc -> lit/active/main (stale info)", out)

    def test_a_refused_push_that_is_not_a_race_still_fails(self):
        with self.assertRaises(RuntimeError):
            self.register([{"refs/heads/main": "c" * 40}], [RuntimeError("git push: remote: protected branch")])

    def test_register_gives_up_after_a_bounded_number_of_races(self):
        refs = [{"refs/heads/main": "c" * 40}] * (LEASE_RACES + 1)
        with self.assertRaises(RuntimeError):
            self.register(refs, [RuntimeError(LOCKED)] * (LEASE_RACES + 1))

    def drain(self, outcomes, pushes=None):
        api = Intake("owner/repo", "main", "trusted", Mock())
        def run(wait):
            if pushes:
                api.pushes += pushes.pop(0)
            outcome = outcomes.pop(0)
            if isinstance(outcome, Exception):
                raise outcome
            return outcome
        with (
            patch.object(api, "_drain", side_effect=run),
            patch(MODULE + ".time.sleep") as sleep,
            patch("builtins.print"),
        ):
            api.drain()
        return sleep

    def test_drain_resumes_after_races_without_spending_its_failure_budget(self):
        # More races than the old four attempts allowed, and a real failure after them.
        sleep = self.drain([RuntimeError(STALE)] * 5 + [RuntimeError("git fetch: network"), "done"])
        sleep.assert_called_once_with(1)

    def test_drain_counts_only_races_with_no_progress_of_its_own_between_them(self):
        races = LEASE_RACES + 3
        # Each pass lands one push of its own before it loses a race: the coordinators take turns.
        self.drain([RuntimeError(STALE)] * races + ["done"], pushes=[1] * (races + 1))

    def test_drain_gives_up_after_consecutive_races(self):
        with self.assertRaises(RuntimeError):
            self.drain([RuntimeError(STALE)] * (LEASE_RACES + 4) + ["done"])


def source(state):
    status = dict(context="trusted", state="SUCCESS", createdAt="2026-12-07T00:00:00Z",
                  creator=dict(login="github-actions"), targetUrl="https://github.com/owner/repo/actions/runs/1")
    return dict(number=1, id="p1", state="OPEN", isDraft=False, isCrossRepository=False, headRefOid="a" * 40,
                headRefName="topic", baseRefName="main", mergeStateStatus=state, reviewDecision=None,
                isInMergeQueue=False, autoMergeRequest=None, unresolvedReview=False,
                headRepository=dict(nameWithOwner="owner/repo"),
                commits=dict(nodes=[dict(commit=dict(oid="a" * 40, status=dict(contexts=[status])))]))


class UnknownMergeStateTests(unittest.TestCase):
    """GitHub answers UNKNOWN for a few seconds after a push while it recomputes mergeability."""

    def register(self, states):
        api = Intake("owner/repo", "main", "trusted", Mock())
        reads = [{1: (source(s), None)} for s in states]
        out = []
        with (
            patch.object(api, "refs", return_value={"refs/heads/main": "c" * 40}),
            patch(MODULE + ".pull_many", side_effect=reads) as pulls,
            patch.object(api, "fetch_commits"),
            patch.object(api, "push") as push,
            patch(intake_guard.__name__ + ".time.sleep") as sleep,
            patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])),
        ):
            try:
                api.register([1])
            except Ineligible:
                pass
        return pulls, push, sleep, out

    def test_ready_reads_an_unknown_source_again_instead_of_holding_it(self):
        pulls, push, sleep, out = self.register(["UNKNOWN", "UNKNOWN", "CLEAN"])
        push.assert_called_once_with([("refs/heads/lit/ready/1", "", "a" * 40)])
        self.assertEqual(pulls.call_args_list[1:], [call("owner/repo", [1])] * 2)
        self.assertEqual(sleep.call_args_list, [call(5)] * 2)
        self.assertEqual(out[0], "GitHub is still computing whether #1 can merge; reading again in 5s.")
        self.assertFalse(any(line.startswith("Hold #1") for line in out))

    def test_a_source_still_unknown_after_the_bounded_reads_is_held(self):
        pulls, push, sleep, out = self.register(["UNKNOWN"] * 4)
        push.assert_not_called()
        self.assertEqual(pulls.call_count, 4)
        self.assertEqual(sleep.call_count, 3)
        self.assertIn("Hold #1: source review or branch requirements are incomplete (UNKNOWN)", out)

    def test_cutting_a_batch_reads_an_unknown_member_again_instead_of_failing_the_pass(self):
        reads = [{1: (source("UNKNOWN"), "a" * 40)}, {1: (source("CLEAN"), "a" * 40)}]
        with (
            patch(intake_guard.__name__ + ".pull_many", side_effect=reads),
            patch(intake_guard.__name__ + ".time.sleep"),
            patch("builtins.print"),
        ):
            green = verify_sources("owner/repo", "main", [[1, "a" * 40]], "trusted")
        self.assertEqual(green, {1: "2026-12-07T00:00:00Z"})


class RequeueTests(unittest.TestCase):
    """A batch the queue removed for a failure none of its PRs could cause goes around once."""

    TIP, MAIN = "f" * 40, "e" * 40

    def advance(self, record, failed, main_status="success", creator="github-actions[bot]", removal_id="r1",
                changes=None):
        api = Intake("owner/repo", "main", "trusted", Mock())
        pr = dict(id="P", number=9, state="OPEN", headRefOid=self.TIP, baseRefName="main", isDraft=False,
                  isInMergeQueue=False, reviewDecision=None, mergeStateStatus="CLEAN")
        removal = dict(id=removal_id, reason="failed_checks")
        timeline = {"repository": {"pullRequest": {"timelineItems": {"nodes": [removal]}}}}
        statuses = dict(statuses=[dict(context="trusted", state=main_status, creator=dict(login=creator))])
        out = []
        with ExitStack() as stack:
            stack.enter_context(patch.object(api, "batch_pr", return_value=pr))
            stack.enter_context(patch.object(api, "direct", return_value=None))
            stack.enter_context(patch(MODULE + ".verify_sources"))
            stack.enter_context(patch(MODULE + ".pull", return_value=(pr, None)))
            stack.enter_context(patch(MODULE + ".graphql", return_value=timeline))
            # The batch PR's own run passed; only the merge-group run failed.
            stack.enter_context(patch(MODULE + ".trusted_status", return_value={"state": "SUCCESS"}))
            stack.enter_context(patch(MODULE + ".member_changes", return_value=changes or {"4": {"agent/Service.cs"}}))
            stack.enter_context(patch.object(api, "failed_reads", return_value=failed))
            self.rest = stack.enter_context(patch(MODULE + ".github.rest", side_effect=lambda m, p, *a, **k: statuses if m == "GET" else {}))
            self.push = stack.enter_context(patch.object(api, "push"))
            self.close = stack.enter_context(patch.object(api, "plan_close"))
            self.notify = stack.enter_context(patch.object(api, "return_to_authors"))
            self.admit = stack.enter_context(patch.object(api, "admit_checked", return_value=False))
            stack.enter_context(patch.object(api, "record", side_effect=lambda value, parent: value))
            stack.enter_context(patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])))
            self.assertIs(api.advance({api.target: self.MAIN, api.active: "lock"}, "lock", record) is not None, True)
        return api, out

    def record(self, **extra):
        return dict(base="b" * 40, tip=self.TIP, members=[[4, "a" * 40]], remaining=[],
                    started="2026-12-07T00:00:00+00:00", **extra)

    UNRELATED = {"src/components/endpoint-workspace-page.browser.test.tsx": dict(
        tracked=["src/components/endpoint-workspace-page.tsx"], absent=[], listings=[])}

    def test_a_solo_batch_failing_only_on_files_it_could_not_touch_goes_around_at_the_same_head(self):
        api, out = self.advance(self.record(), self.UNRELATED)
        self.close.assert_not_called()
        self.notify.assert_not_called()
        self.push.assert_called_once_with([(api.active, "lock", dict(self.record(), requeued="r1"))])
        posts = [c for c in self.rest.call_args_list if c.args[0] == "POST"]
        self.assertEqual(len(posts), 1)
        self.assertEqual(posts[0].args[1], "repos/owner/repo/issues/9/comments")
        body = posts[0].kwargs["body"]["body"]
        self.assertIn(f"`main` at `{self.MAIN}` passed `trusted`", body)
        self.assertIn("nothing is marked as passed", body)
        self.assertIn("- Failing tests: `src/components/endpoint-workspace-page.browser.test.tsx`", body)
        self.assertIn(f"Batch #9: no PR aboard changed anything `src/components/endpoint-workspace-page.browser.test.tsx` "
                      f"read, and main at {self.MAIN[:12]} passed trusted; queueing the same head once more.", out)

    def test_the_next_pass_enqueues_the_same_head_without_a_new_push(self):
        self.advance(self.record(requeued="r1"), self.UNRELATED)
        self.admit.assert_called_once()
        self.assertIsNone(self.admit.call_args.args[4])
        self.close.assert_not_called()

    def test_a_second_failure_sends_the_source_back_as_before(self):
        self.advance(self.record(requeued="r1"), self.UNRELATED, removal_id="r2")
        self.close.assert_called_once()
        self.assertEqual(self.close.call_args.kwargs, dict(reject=[[4, "a" * 40]]))
        self.notify.assert_called_once()

    def test_a_failing_file_that_read_the_change_is_never_requeued(self):
        related = {"agent/ServiceTests.cs": dict(tracked=["agent/Service.cs"], absent=[], listings=[])}
        self.advance(self.record(), related)
        self.push.assert_not_called()
        self.close.assert_called_once()
        self.notify.assert_called_once()

    def test_without_receipts_the_source_goes_back_as_before(self):
        self.advance(self.record(), {})
        self.push.assert_not_called()
        self.notify.assert_called_once()

    def test_a_branch_that_did_not_pass_is_not_a_reason_to_go_around(self):
        for status, creator in (("failure", "github-actions[bot]"), ("success", "someone")):
            with self.subTest(status=status, creator=creator):
                self.advance(self.record(), self.UNRELATED, main_status=status, creator=creator)
                self.push.assert_not_called()
                self.notify.assert_called_once()


if __name__ == "__main__":
    unittest.main()
