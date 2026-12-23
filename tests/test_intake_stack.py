"""Stacked flights: how deep the stack may go and what the batch plan says about it."""
import argparse
import subprocess
import unittest
from unittest.mock import Mock, patch

from concurrent_merge.cli import stack_depth_option
from concurrent_merge.intake import STACK_RED_LIMIT, Intake, flight_red, stack_depth_for
from test_intake_board import said


def api(**options):
    return Intake("owner/repo", "main", "trusted", Mock(), **options)


def flight(sources, red=None, **more):
    record = dict(tip="c" * 40, members=[[n, "x"] for n in range(1, sources + 1)],
                  started="2026-01-01T00:00:00+00:00", **more)
    if red:
        record["red"] = red
    return record


class StackDepthTests(unittest.TestCase):
    def test_fixed_depths_ignore_the_red_share(self):
        self.assertEqual(stack_depth_for(0, flight(1, [1, 100])), 0)
        self.assertEqual(stack_depth_for(1, flight(30, [60, 100])), 1)
        self.assertEqual(stack_depth_for("plan", flight(1)), 0)

    def test_auto_follows_the_chance_that_the_flight_in_the_air_goes_red(self):
        # Prior red share 0.02: 14 aboard are 25% likely red, 15 are not under the limit.
        self.assertLessEqual(flight_red(flight(14)), STACK_RED_LIMIT)
        self.assertGreater(flight_red(flight(15)), STACK_RED_LIMIT)
        self.assertEqual(stack_depth_for("auto", flight(14)), 1)
        self.assertEqual(stack_depth_for("auto", flight(15)), 0)
        # The same three sources on either side of the limit as the recent red share moves.
        self.assertEqual(stack_depth_for("auto", flight(3, [1, 10])), 1)
        self.assertEqual(stack_depth_for("auto", flight(3, [3, 10])), 0)
        # A full --max-batch auto batch is red about half the time at any share, so it never stacks.
        self.assertEqual(stack_depth_for("auto", flight(32)), 0)

    def test_the_option_takes_auto_plan_zero_or_one_and_refuses_deeper_stacks(self):
        self.assertEqual([stack_depth_option(t) for t in ("auto", "plan", "0", "1")], ["auto", "plan", 0, 1])
        for bad in ("2", "-1", "01", "", "deep"):
            with self.assertRaises(argparse.ArgumentTypeError):
                stack_depth_option(bad)

    def test_auto_keeps_the_red_counts_between_batches_like_max_batch_auto(self):
        # finish() keeps an idle record that holds red counts only when one of the two is auto.
        for options, kept in (({"stack_depth": "auto"}, True), ({"max_batch": "auto"}, True), ({"stack_depth": 1}, False)):
            intake = api(**options)
            intake.record = Mock(side_effect=lambda row, lock: "kept" if row.get("red") else "x")
            edits = intake.finish_edits({}, "lock", dict(members=[], remaining=[], red=[1.0, 5.0]), [])
            self.assertEqual(edits[-1][2] == "kept", kept)


class PlanLineTests(unittest.TestCase):
    record = flight(1)
    refs = {"refs/heads/lit/ready/4": "4" * 40}

    def plan(self, successor=None, record=None, group=False, refs=None, **options):
        intake = api(**options)
        intake.group_seen = group
        return said(lambda: intake.in_flight(self.refs if refs is None else refs, record or self.record, successor))[0]

    def test_with_stacking_off_the_line_is_the_one_flight_line(self):
        self.assertEqual(
            self.plan(),
            "Batch plan: no new batch while cccccccccccc is in flight with 1 aboard; 1 ready PR waits for it (#4).",
        )

    def test_a_ready_pr_is_told_it_stacks_only_while_that_is_true(self):
        wait = "; a ready PR stacks behind it once GitHub assigns it a protected group."
        self.assertTrue(self.plan(stack_depth=1).endswith(wait))
        # Once the group is assigned and nothing could be cut, or with nothing to stack, or on an
        # isolating or splitting flight, the line says nothing about stacking.
        for line in (self.plan(stack_depth=1, group=True),
                     self.plan(stack_depth=1, refs={}),
                     self.plan(stack_depth=1, record=dict(self.record, isolating=True)),
                     self.plan(stack_depth=1, record=dict(self.record, remaining=[[[9, "x"]]]))):
            self.assertNotIn("stack", line)

    def test_a_flight_likely_to_go_red_holds_the_stack_at_zero_and_says_why(self):
        big = flight(32)
        big["members"] = [[n, "x"] for n in range(10, 42)]
        line = self.plan(stack_depth="auto", record=big)
        self.assertIn("stacking holds at depth 0: this flight is 0.48 likely to go red (limit 0.25)", line)

    def test_plan_mode_says_what_it_would_do(self):
        self.assertTrue(self.plan(stack_depth="plan").endswith(
            "; a ready PR would stack behind it once GitHub assigns it a protected group."))

    def test_a_stacked_flight_is_named_and_its_sources_are_not_at_the_gate(self):
        refs = {**self.refs, "refs/heads/lit/ready/5": "5" * 40, "refs/heads/lit/ready/6": "6" * 40}
        successor = dict(tip="d" * 40, members=[[5, "x"]], successor_of=dict(number=77, headRefOid="c" * 40))
        intake = api(stack_depth=1)
        lines = said(lambda: intake.in_flight(refs, self.record, successor))
        self.assertIn("1 aboard; 2 ready PRs wait for it (#4, #6); flight dddddddddddd is stacked behind it", lines[0])
        self.assertEqual(lines[1], "Flight board [main] | flight dddddddddddd | lands with flight cccccccccccc, behind it")
        self.assertTrue(lines[2].endswith("| 2 at the gate"))
        quiet = said(lambda: api(stack_depth=1, flight_board=False).in_flight(refs, self.record, successor))
        self.assertEqual(len(quiet), 1)

    def test_an_independent_flight_occupies_the_other_lane_even_with_stacking_off(self):
        refs = {**self.refs, "refs/heads/lit/ready/5": "5" * 40, "refs/heads/lit/parallel/main": "lock"}
        peer = dict(tip="d" * 40, members=[[5, "5" * 40]])
        for mode in (0, 1, "auto", "plan"):
            intake = api(stack_depth=mode)
            lines = said(lambda: intake.in_flight(refs, self.record, parallel=peer))
            self.assertIn("1 ready PR waits for it (#4); flight dddddddddddd is checking #5 in parallel.", lines[0])
            self.assertEqual(lines[1], "Flight board [main] | flight dddddddddddd | #5 in parallel")
            self.assertTrue(lines[2].endswith("| 1 at the gate"))
            self.assertEqual(said(lambda: intake.plan_stack(refs, self.record, 77)), [])
        quiet = said(lambda: api(flight_board=False).in_flight(refs, self.record, parallel=peer))
        self.assertEqual(quiet, [lines[0]])
        previous = dict(peer, successor_of=dict(number=77, headRefOid="c" * 40))
        resumed = said(lambda: api().in_flight(refs, self.record, parallel=previous))
        self.assertIn("1 ready PR waits for it (#4); flight dddddddddddd is stacked behind it", resumed[0])
        self.assertTrue(resumed[2].endswith("| 1 at the gate"))

    def test_an_unreadable_parallel_lane_has_no_speculative_count_or_stack(self):
        refs = {**self.refs, "refs/heads/lit/parallel/main": "bad"}
        intake = api(stack_depth="plan")
        lines = said(lambda: intake.in_flight(refs, self.record))
        self.assertIn("ready count unavailable", lines[0])
        self.assertNotIn("at the gate", "".join(lines))
        self.assertNotIn("would stack", "".join(lines))

    def test_only_a_stacked_successor_counts_as_one_not_an_isolated_sibling(self):
        intake = api(stack_depth=1)
        sibling = dict(tip="d" * 40, members=[[5, "x"]])
        stacked = dict(sibling, successor_of=dict(number=77, headRefOid="c" * 40))
        with patch.object(intake, "state", side_effect=[sibling, stacked]):
            self.assertIsNone(intake.successor_record("ref"))
            self.assertEqual(intake.successor_record("ref"), stacked)
        self.assertIsNone(api().successor_record("ref"))


class SuccessorTests(unittest.TestCase):
    def cut(self, **options):
        intake_api = api(**options)
        record = dict(tip="c" * 40, members=[[1, "a"]], remaining=[])
        refs = {"refs/heads/lit/ready/2": "2" * 40}
        with (
            patch.object(intake_api, "assemble", return_value=("b" * 40, "d" * 40)) as assemble,
            patch.object(intake_api, "claim") as claim,
            patch.object(intake_api, "record", return_value="record"),
        ):
            lines = said(lambda: intake_api.start_successor(refs, "lock", record, 77))
        return assemble, claim, lines

    def test_the_plan_names_the_flight_it_is_stacked_behind(self):
        assemble, claim, lines = self.cut(stack_depth=1)
        self.assertEqual(assemble.call_args.args[3],
                         "stacked behind flight cccccccccccc (#77) at depth 1; no batch limit")
        self.assertEqual(claim.call_args.kwargs["successor_of"], dict(headRefOid="c" * 40, number=77))
        self.assertEqual(lines[0], "Prepared batch dddddddddddd behind native PR #77.")
        self.assertEqual(lines[1],
                         "Flight board [main] | flight dddddddddddd | lands with flight cccccccccccc, behind it (depth 1)")

    def test_the_board_line_is_left_out_when_the_board_is_off(self):
        self.assertEqual(len(self.cut(stack_depth=1, flight_board=False)[2]), 1)


class PlanModeTests(unittest.TestCase):
    def test_plan_mode_names_what_it_would_stack_and_cuts_nothing(self):
        intake = api(stack_depth="plan")
        refs = {f"refs/heads/lit/ready/{n}": f"{n:040x}" for n in (1, 2, 3)}
        record = flight(1)
        record["started"] = "2026-01-01T00:00:00+00:00"
        with patch.object(intake, "assemble") as assemble, patch.object(intake, "claim") as claim:
            lines = said(lambda: intake.plan_stack(refs, record, 77))
        self.assertEqual(len(lines), 1)
        self.assertRegex(lines[0], r"^Stack plan: would stack #2, #3 behind flight cccccccccccc \(#77\), \d+s after it took off; nothing was cut\.$")
        assemble.assert_not_called()
        claim.assert_not_called()
        self.assertEqual(said(lambda: intake.plan_stack({}, record, 77)), [])


class TreeRuleTests(unittest.TestCase):
    def test_a_group_counts_as_ours_only_when_its_first_parent_is_on_the_branch(self):
        intake = api()
        refs = {intake.target: "f" * 40}
        for code, expected in ((0, True), (1, False)):
            intake.repo.run = Mock(return_value=subprocess.CompletedProcess([], code))
            with patch.object(intake, "fetch_commits"):
                self.assertIs(intake.group_on_branch(refs, "a" * 40), expected)
            self.assertEqual(intake.repo.run.call_args.args, ("merge-base", "--is-ancestor", "a" * 40 + "^1", "f" * 40))
        with patch.object(intake, "fetch_commits", side_effect=RuntimeError("gone")):
            self.assertFalse(intake.group_on_branch(refs, "a" * 40))


if __name__ == "__main__":
    unittest.main()
