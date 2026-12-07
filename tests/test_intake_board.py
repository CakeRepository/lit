"""The batch plan lines, the boarding window and the flight board of the intake."""
from datetime import datetime, timedelta, timezone
from pathlib import Path
import unittest
from unittest.mock import Mock, patch

from concurrent_merge import github, intake
from concurrent_merge.intake import Intake, landed_note, limit_note, returned_note
from concurrent_merge.intake_guard import awaiting_check, eligibility


def ago(seconds):
    return (datetime.now(timezone.utc) - timedelta(seconds=seconds)).isoformat()


def said(call):
    """The lines `call` prints."""
    out = []
    with patch("builtins.print", side_effect=lambda *a, **k: out.append(a[0])):
        call()
    return out


class PlanLineTests(unittest.TestCase):
    def test_the_limit_note_names_where_the_size_came_from(self):
        self.assertEqual(limit_note("auto", {}), "auto limit 32 from a recent red share of 0.02")
        self.assertEqual(limit_note("auto", {"red": [1, 1]}), "auto limit 4 from a recent red share of 0.18")
        self.assertEqual(limit_note(8, {}), "max-batch 8")
        self.assertEqual(limit_note(None, {}), "no batch limit")

    def test_assemble_says_how_many_are_ready_how_many_it_takes_and_why(self):
        api = Intake("owner/repo", "main", "trusted", Mock(path=Path("unused.git")))
        refs = {api.target: "f" * 40, **{f"refs/heads/lit/ready/{i}": f"{i:040x}" for i in range(1, 6)}}
        sources = {i: ({"author": {"login": "a"}}, f"{i:040x}") for i in range(1, 6)}
        with (
            patch.object(intake, "pull_many", return_value=sources),
            patch.object(intake, "eligibility", return_value=None),
            patch.object(api, "fetch_commits"),
            patch.object(intake, "verified_changes", return_value=[]),
            patch.object(intake, "Engine"),
        ):
            lines = said(lambda: api.assemble(refs, None, 3, "max-batch 3"))
        self.assertEqual([line for line in lines if "ready PRs" in line],
                         ["Batch plan: taking 3 of 5 ready PRs (max-batch 3; the rest wait for the next batch)."])

    def test_the_plan_line_names_a_limit_only_when_it_bound_and_never_prints_empty_parentheses(self):
        api = Intake("owner/repo", "main", "trusted", Mock(path=Path("unused.git")))
        refs = {api.target: "f" * 40, **{f"refs/heads/lit/ready/{i}": f"{i:040x}" for i in range(1, 4)}}
        sources = {i: ({"author": {"login": "a"}}, f"{i:040x}") for i in range(1, 4)}
        for limit, sized, expected in (
            (32, True, "Batch plan: taking 3 of 3 ready PRs."),  # the auto limit of 32 did not bind
            (None, True, "Batch plan: taking 3 of 3 ready PRs."),
            (None, False, "Batch plan: taking 3 of 3 ready PRs (re-testing a suspect group)."),
        ):
            with (
                patch.object(intake, "pull_many", return_value=sources),
                patch.object(intake, "eligibility", return_value=None),
                patch.object(api, "fetch_commits"),
                patch.object(intake, "verified_changes", return_value=[]),
                patch.object(intake, "Engine"),
            ):
                lines = said(lambda: api.assemble(refs, None, limit, "re-testing a suspect group" if not sized else "auto limit 32", False, sized))
            plan = [line for line in lines if line.startswith("Batch plan")]
            self.assertEqual(plan, [expected])
            self.assertFalse(any("()" in line for line in lines))

    def test_a_batch_in_the_air_says_what_waits_for_it(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        refs = {f"refs/heads/lit/ready/{n}": f"{n:040x}" for n in (3, 4, 5)}
        record = dict(tip="c" * 40, members=[[3, "x"]], started=ago(412))
        lines = said(lambda: api.in_flight(refs, record))
        self.assertEqual(lines[0], "Batch plan: no new batch while cccccccccccc is in flight with 1 aboard; "
                                   "2 ready PRs wait for it (#4, #5).")
        self.assertRegex(lines[1], r"^Flight board \[main\] \| flight cccccccccccc \| 1 aboard \| in the air 41\ds \| 2 at the gate$")
        quiet = Intake("owner/repo", "main", "trusted", Mock(), flight_board=False)
        self.assertEqual(len(said(lambda: quiet.in_flight({}, record))), 1)
        self.assertIn("nothing else is ready", said(lambda: quiet.in_flight({}, record))[0])


class BoardingTests(unittest.TestCase):
    """One ready PR and others still running their required check."""

    def cut(self, *, window=300, pending=(5, 7), green=60, limit=None, ready=1, flight_board=True):
        api = Intake("owner/repo", "main", "trusted", Mock(path=Path("unused.git")), boarding=window,
                     flight_board=flight_board)
        api.pending = list(pending)
        refs = {api.target: "f" * 40, **{f"refs/heads/lit/ready/{i}": f"{i:040x}" for i in range(1, ready + 1)}}
        sources = {i: ({"author": {"login": "a"}}, f"{i:040x}") for i in range(1, ready + 1)}
        with (
            patch.object(intake, "pull_many", return_value=sources),
            patch.object(intake, "eligibility", return_value=None),
            patch.object(intake, "trusted_status", return_value=dict(createdAt=ago(green))),
            patch.object(api, "fetch_commits"),
            patch.object(intake, "verified_changes", return_value=[]) as verified,
            patch.object(intake, "Engine"),
        ):
            lines = said(lambda: api.assemble(refs, None, limit, "why", True))
        return api, verified, lines

    def test_a_lone_ready_pr_waits_while_another_is_still_checking(self):
        api, verified, lines = self.cut()
        self.assertTrue(api.boarding_hold)
        verified.assert_not_called()
        boarding = next(line for line in lines if line.startswith("Batch plan: holding"))
        self.assertRegex(boarding, r"^Batch plan: holding 1 of 1 ready PRs \(#5, #7 still running the required check; "
                                   r"up to 2[34]\ds more of the 300s window since #1 went green\)\.$")
        self.assertFalse(any(line.startswith("Batch plan: taking") for line in lines))  # no limit named, none bound
        self.assertTrue(any(line.startswith("Flight board [main] | boarding | 1 aboard (#1)") for line in lines))

    def test_the_wait_ends_when_the_window_has_passed(self):
        api, verified, lines = self.cut(green=301)
        self.assertFalse(api.boarding_hold)
        verified.assert_called_once()
        self.assertTrue(any(line.startswith("Boarding closed: #1 went green 301s ago") for line in lines))

    def test_nothing_else_close_means_no_wait(self):
        api, verified, lines = self.cut(pending=())
        self.assertFalse(api.boarding_hold)
        verified.assert_called_once()
        self.assertFalse(any("Boarding" in line for line in lines))

    def test_a_window_of_zero_keeps_the_old_behaviour(self):
        api, verified, lines = self.cut(window=0)
        self.assertFalse(api.boarding_hold)
        verified.assert_called_once()
        self.assertFalse(any("Boarding" in line for line in lines))

    def test_two_ready_prs_leave_together_without_waiting(self):
        api, verified, _ = self.cut(ready=2)
        self.assertFalse(api.boarding_hold)
        verified.assert_called_once()

    def test_a_batch_limited_to_one_never_waits(self):
        api, verified, _ = self.cut(ready=3, limit=1)
        self.assertFalse(api.boarding_hold)
        verified.assert_called_once()

    def test_the_board_can_be_turned_off_without_changing_the_wait(self):
        api, verified, lines = self.cut(flight_board=False)
        self.assertTrue(api.boarding_hold)
        self.assertFalse(any(line.startswith("Flight board") for line in lines))

    def test_a_held_pass_stops_quietly_and_the_next_one_cuts_after_the_window(self):
        api = Intake("owner/repo", "main", "trusted", Mock(), boarding=300)
        refs = {api.target: "a" * 40, "refs/heads/lit/ready/1": "1" * 40}

        def held(*_args):
            api.boarding_hold = True

        with patch.object(api, "refs", return_value=refs), patch.object(api, "assemble", side_effect=held) as assemble:
            lines = said(lambda: api._drain(wait=False))
        assemble.assert_called_once()
        self.assertEqual(assemble.call_args.args[4], True)  # a fresh cut may board
        self.assertNotIn("No eligible source requests remain.", lines)
        self.assertFalse(api.boarding_hold)

    def test_a_suspect_group_never_waits_for_boarding(self):
        api = Intake("owner/repo", "main", "trusted", Mock(), boarding=300)
        record = dict(remaining=[[[4, "d" * 40]]])
        with (
            patch.object(api, "refs", return_value={api.active: "lock", "refs/heads/lit/ready/4": "d" * 40}),
            patch.object(api, "state", side_effect=[record, {}]),
            patch.object(api, "assemble", return_value=None) as assemble,
            patch.object(api, "finish"),
        ):
            api._drain(wait=False)
        self.assertNotIn(True, assemble.call_args_list[0].args[3:])

    def pr(self, state, **over):
        status = dict(context="trusted", state=state, createdAt=ago(5), creator=dict(login="github-actions"),
                      targetUrl="https://github.com/owner/repo/actions/runs/9")
        pr = dict(state="OPEN", isDraft=False, baseRefName="main", isCrossRepository=False,
                  headRepository=dict(nameWithOwner="owner/repo"), headRefName="topic", headRefOid="a" * 40,
                  unresolvedReview=False, isInMergeQueue=False, autoMergeRequest=None, reviewDecision=None,
                  mergeStateStatus="BLOCKED",
                  commits=dict(nodes=[dict(commit=dict(oid="a" * 40, status=dict(contexts=[status])))]))
        return dict(pr, **over)

    def test_only_a_running_required_check_counts_as_close(self):
        def close(pr):
            reason = eligibility("owner/repo", "main", pr, "a" * 40, "trusted")
            return awaiting_check("owner/repo", pr, "a" * 40, "trusted", reason, datetime.now(timezone.utc))

        def aged(seconds, **over):
            pr = self.pr("PENDING", **over)
            pr["commits"]["nodes"][0]["commit"]["status"]["contexts"][0]["createdAt"] = ago(seconds)
            return pr

        self.assertTrue(close(aged(3500)))
        self.assertFalse(close(aged(3700)))  # a pending status over an hour old is stale, not close
        self.assertTrue(close(self.pr("PENDING", mergeStateStatus="UNSTABLE")))
        self.assertFalse(close(self.pr("PENDING", mergeStateStatus="DIRTY")))  # a conflict is not close
        self.assertFalse(close(self.pr("PENDING", mergeStateStatus="BEHIND")))

        self.assertTrue(close(self.pr("PENDING")))
        self.assertTrue(close(self.pr("EXPECTED")))
        self.assertFalse(close(self.pr("FAILURE")))  # failed is not close
        self.assertFalse(close(self.pr("ERROR")))
        self.assertFalse(close(self.pr("SUCCESS", mergeStateStatus="CLEAN")))  # nothing to wait for
        self.assertFalse(close(self.pr("PENDING", isDraft=True)))
        self.assertFalse(close(self.pr("PENDING", reviewDecision="CHANGES_REQUESTED")))
        self.assertFalse(close(self.pr("PENDING", unresolvedReview=True)))
        self.assertFalse(close(self.pr("PENDING", headRefOid="b" * 40)))  # the status belongs to another head

    def test_register_notes_running_checks_only_during_a_tick(self):
        api = Intake("owner/repo", "main", "trusted", Mock(), boarding=300)
        sources = {5: (self.pr("PENDING"), None), 6: (self.pr("FAILURE"), None)}
        for tick, expected in ((True, [5]), (False, [])):
            api.scout, api.pending = tick, []
            with (patch.object(intake, "pull_many", return_value=sources), patch.object(api, "refs", return_value={}),
                  patch("builtins.print")):
                with self.assertRaises(intake.Ineligible):
                    api.register([5, 6])
            self.assertEqual(api.pending, expected)

    def test_a_head_lit_sent_back_is_never_close_even_while_its_check_runs(self):
        api = Intake("owner/repo", "main", "trusted", Mock(), boarding=300)
        api.scout = True
        sources = {5: (self.pr("PENDING"), None), 6: (self.pr("PENDING"), None)}
        refs = {intake.reject_ref(5): "a" * 40, intake.reject_ref(6): "c" * 40}  # 6 was rejected at another head
        with (patch.object(intake, "pull_many", return_value=sources), patch.object(api, "refs", return_value=refs),
              patch.object(intake, "awaiting_check", wraps=intake.awaiting_check) as awaiting, patch("builtins.print")):
            with self.assertRaises(intake.Ineligible):
                api.register([5, 6])
        self.assertEqual(api.pending, [6])
        self.assertEqual([c.args[1] for c in awaiting.call_args_list], [sources[6][0]])  # the rejected head never asked

    def test_tick_scouts_and_forgets(self):
        api = Intake("owner/repo", "main", "trusted", Mock())
        seen = []
        with (
            patch("concurrent_merge.intake.github.rest_pages", return_value=iter([{"number": 4, "pull_request": {}}])),
            patch.object(api, "take_over"),
            patch.object(api, "release_unlabelled"),
            patch.object(api, "register", side_effect=lambda _: seen.append(api.scout)),
            patch.object(api, "drain", side_effect=lambda **_: seen.append(api.scout)),
        ):
            api.tick("lit-ready")
        self.assertEqual(seen, [True, False])
        self.assertEqual(api.pending, [])


class FlightNoteTests(unittest.TestCase):
    def test_a_landing_note_counts_the_crew_and_leads_with_intake_to_landed(self):
        self.assertEqual(
            landed_note("Batch #12", "main", 31, 140),
            "Wheels down. Batch #12 landed on `main` with 31 other PRs.\n\n"
            "Intake to landed: 2 min 20 s.\n",
        )
        self.assertIn("with 1 other PR.", landed_note("Batch #12", "main", 1, 120))
        self.assertIn("Intake to landed: 120s.", landed_note("Batch #12", "main", 1, 120))
        self.assertTrue(landed_note("Batch #12", "main", 0, None).endswith("flying solo.\n"))
        # Only the batch PR is named: a PR number in a comment links that PR.
        self.assertEqual(landed_note("Batch #12", "main", 31, 140).count("#"), 1)

    def test_a_go_around_opens_the_return_note_and_changes_nothing_after_it(self):
        plain = returned_note(5, "b" * 40, "a" * 40, "suite", ["t1"])
        board = returned_note(5, "b" * 40, "a" * 40, "suite", ["t1"], True)
        self.assertTrue(board.startswith("Go-around: batch #5 could not land with this PR aboard"))
        self.assertTrue(board.endswith(plain))
        self.assertIn("- Failed check: `suite`\n", board)
        self.assertIn("- Failing tests: `t1`\n", board)
        self.assertTrue(plain.startswith("lit sent this PR back."))

    def landed(self, board=True, notes=True, error=None):
        api = Intake("owner/repo", "main", "trusted", Mock(), flight_board=board, flight_notes=notes)
        record = dict(members=[[1, "a" * 40], [2, "b" * 40]], started="2023-11-14T22:10:00+00:00")
        with patch(Intake.__module__ + ".github.rest", side_effect=error) as rest:
            lines = said(lambda: api.landed_notes("Batch #9", record, "2023-11-14T22:13:00+00:00"))
        return rest, lines

    def test_each_source_gets_one_note_when_its_flight_lands(self):
        rest, lines = self.landed()
        self.assertEqual([c.args[:2] for c in rest.call_args_list], [
            ("POST", "repos/owner/repo/issues/1/comments"), ("POST", "repos/owner/repo/issues/2/comments")])
        for call in rest.call_args_list:
            self.assertEqual(call.kwargs["body"]["body"], landed_note("Batch #9", "main", 1, 180))
        self.assertEqual(lines, ["Flight board [main] | Batch #9 | 2 aboard | landed, 180s from intake",
                                 "Told #1 how its flight went.", "Told #2 how its flight went."])

    def test_notes_are_opt_in_and_the_board_line_stays_on(self):
        rest, lines = self.landed(notes=False)
        rest.assert_not_called()
        self.assertEqual(lines, ["Flight board [main] | Batch #9 | 2 aboard | landed, 180s from intake"])

    def test_everything_off_prints_and_posts_nothing(self):
        rest, lines = self.landed(board=False, notes=False)
        rest.assert_not_called()
        self.assertEqual(lines, [])

    def test_a_note_that_cannot_be_posted_never_fails_a_landing(self):
        for error in (github.GitHubError("GitHub 403"), OSError("reset"), ValueError("bad"), RuntimeError("boom")):
            rest, lines = self.landed(error=error)
            self.assertEqual(rest.call_count, 2)
            self.assertEqual(lines, ["Flight board [main] | Batch #9 | 2 aboard | landed, 180s from intake"])

    def test_minutes_appear_only_above_two_minutes(self):
        self.assertEqual(intake.duration(120), "120s")
        self.assertEqual(intake.duration(121), "2 min 1 s")
        for word in ("on time", "late", "target"):
            self.assertNotIn(word, landed_note("Batch #1", "main", 1, 500))


if __name__ == "__main__":
    unittest.main()
