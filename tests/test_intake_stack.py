"""Stacked flights: how deep the stack may go and what the batch plan says about it."""
import argparse
import unittest
from unittest.mock import Mock, patch

from concurrent_merge.cli import stack_depth_option
from concurrent_merge.intake import Intake, stack_depth_for
from test_intake_board import said


def api(**options):
    return Intake("owner/repo", "main", "trusted", Mock(), **options)


class StackDepthTests(unittest.TestCase):
    def test_fixed_depths_ignore_the_red_share(self):
        self.assertEqual(stack_depth_for(0, {"red": [1, 100]}), 0)
        self.assertEqual(stack_depth_for(1, {"red": [60, 100]}), 1)

    def test_auto_stacks_while_red_is_rare_and_stops_when_most_come_back_red(self):
        self.assertEqual(stack_depth_for("auto", {}), 1)
        self.assertEqual(stack_depth_for("auto", {"red": [10, 100]}), 1)
        self.assertEqual(stack_depth_for("auto", {"red": [60, 100]}), 0)

    def test_the_option_takes_auto_zero_or_one_and_refuses_deeper_stacks(self):
        self.assertEqual([stack_depth_option(t) for t in ("auto", "0", "1")], ["auto", 0, 1])
        for bad in ("2", "-1", "01", "", "deep"):
            with self.assertRaises(argparse.ArgumentTypeError):
                stack_depth_option(bad)


class PlanLineTests(unittest.TestCase):
    record = dict(tip="c" * 40, members=[[3, "x"]], started="2026-01-01T00:00:00+00:00")
    refs = {"refs/heads/lit/ready/4": "4" * 40}

    def plan(self, successor=None, record=None, **options):
        return said(lambda: api(**options).in_flight(self.refs, record or self.record, successor))[0]

    def test_with_stacking_off_the_line_is_the_one_flight_line(self):
        self.assertEqual(
            self.plan(),
            "Batch plan: no new batch while cccccccccccc is in flight with 1 aboard; 1 ready PR waits for it (#4).",
        )

    def test_a_ready_pr_is_told_it_stacks_once_the_flight_has_a_protected_group(self):
        self.assertTrue(self.plan(stack_depth=1).endswith(
            "1 ready PR waits for it (#4); a ready PR stacks behind it once GitHub assigns it a protected group."))

    def test_a_high_red_share_holds_the_stack_at_zero_and_says_why(self):
        line = self.plan(stack_depth="auto", record=dict(self.record, red=[60, 100]))
        self.assertIn("stacking holds at depth 0 while the recent red share is 0.57", line)

    def test_a_stacked_flight_is_named_with_the_flight_it_lands_with(self):
        lines = said(lambda: api(stack_depth=1).in_flight(self.refs, self.record, "d" * 40))
        self.assertIn("flight dddddddddddd is stacked behind it (depth 1 of 1)", lines[0])
        self.assertEqual(lines[1], "Flight board [main] | flight dddddddddddd | lands with flight cccccccccccc, behind it")
        quiet = said(lambda: api(stack_depth=1, flight_board=False).in_flight(self.refs, self.record, "d" * 40))
        self.assertEqual(len(quiet), 1)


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


if __name__ == "__main__":
    unittest.main()
