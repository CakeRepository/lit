"""Drive the real `lit intake` through simulated days of pull requests (see landing_world.py)."""

import argparse
import json
import os
import random
import subprocess
import sys
import tempfile
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import patch

from landing_world import ACTIONS, LAND, REPO, START, Job, Workflow, World


def github(*jobs, **world):
    """Batches go through GitHub's own merge queue."""
    ci = Workflow(jobs=jobs or (Job("test"),), on=("pull_request", "merge_group"))
    return dict(workflows=(ci,), queue=True, **world), ("--max-batch", "auto")


def pulling(*flows, **world):
    """lit's own queue, with an App's token: every batch is a pull request, and these run on it."""
    home = Workflow("lit", "lit.yml", (Job(LAND, lit=True),), on=())
    return dict(workflows=flows, lit=home, **world), ("--queue", "lit")


def pull(*jobs, **world):
    return pulling(Workflow(jobs=jobs or (Job("test"),)), **world)


def calling(called, *others, **world):
    """lit's own queue with nothing but the token every workflow has: its own workflow has a job for
    each of the `called` workflows. The `others` run by themselves."""
    jobs = [job for caller, flow in called.items() for job in flow.called(caller)[:-1]]
    land = Job(LAND, needs=tuple(job.name for job in jobs), collects=True, lit=True)
    home = Workflow("lit", "lit.yml", (*jobs, land), on=("workflow_dispatch",), calls=called)
    settings = dict(workflows=(*called.values(), *others), lit=home, app=False, **world)
    return settings, ("--queue", "lit", "--dispatch", "lit.yml")


def dispatch(*jobs, **world):
    return calling(dict(flight=Workflow(jobs=jobs or (Job("test"),))), **world)


def files(world, tree):
    """The names of all files in `tree`."""
    return set(world.git("ls-tree", "-r", "--name-only", tree).split())


def holds(world, tree, *paths):
    """Whether every one of `paths` is in `tree`."""
    return set(paths) <= files(world, tree)


def met(world, tree):
    """Whether a changes/N says `good M` in a tree that also has changes/M."""
    words = world.words(tree)
    return any(w[1:] and w[1] in words for w in words.values())


def code(world, tree):
    """Whether what changed (see `World.looks`) is more than `document`s."""
    words = world.words(tree)
    return any(path.startswith("changes/") and words.get(path[8:]) != ["document"] for path in world.changed)


def crowd(world, tree):
    """Whether `tree` has more than one change that is not on the branch: that of a batch."""
    return len(world.words(tree).keys() - world.words(world.tree(world.main)).keys()) > 1


class Day:
    """Authors open and fix pull requests, CI answers, and a pass runs soon after anything that
    starts lit's workflow, one at a time."""

    def __init__(self, world, *options, boot=35, spend=20, every=3600, fix_after=900):
        self.world, self.options = world, options
        self.boot, self.spend, self.every, self.fix_after = boot, spend, every, fix_after
        self.log, self.passes, self.failed, self.fixing, self.returned = [], 0, 0, set(), {}
        self.chaos = None  # () -> dict of World.lit keywords, to kill some passes

    def arrive(self, delay, word="good", **extra):
        self.world.at(delay, lambda: self.world.open(word, **extra))

    def tick(self, job=None):
        world = self.world
        code, out = world.lit(*self.options, "tick", inside=job, **(self.chaos() if self.chaos else {}))
        self.passes += 1
        self.log.append((world.now, code, out))
        self.failed += code != 0
        self.repair()

    def repair(self):
        """Someone fixes what came back, and rebases what conflicts."""
        world = self.world
        sent_back = world.refs("refs/heads/lit/rejected")
        for n, pr in list(world.pulls.items()):
            if pr.state != "OPEN" or pr.batch or (n, pr.head) in self.fixing:
                continue
            jobs = [job for run in world.newest(pr.head) if run.workflow is not world.home for job in run.jobs]
            red = any(job.conclusion in ("FAILURE", "CANCELLED") for job in jobs)
            if "lit-returned" not in pr.labels:
                self.returned.pop(n, None)
            elif self.returned.setdefault(n, pr.head) == pr.head or sent_back.get(f"refs/heads/lit/rejected/{n}") == pr.head:
                red = True
            if red or world.merge(world.main, pr.head) is None:
                self.fixing.add((n, pr.head))
                world.at(self.fix_after, self.fix, n, pr.head)

    def fix(self, n, head):
        pr = self.world.pulls[n]
        if pr.state != "OPEN":
            self.fixing.discard((n, head))  # until someone opens it again
        elif pr.head == head:
            self.world.push(n, "good", update=True)

    def busy(self):
        return any(pr.state == "OPEN" and not pr.batch for pr in self.world.pulls.values())

    def play(self, hours, settle=12, until=lambda: False):
        """Run `hours` of the day, then up to `settle` more until everything landed; or `until`."""
        world, start = self.world, self.world.now
        cron, due, jobs = world.now + self.every, None, []
        while world.now < start + (hours + settle) * 3600:
            if until() or (world.now >= start + hours * 3600 and not self.busy() and not world.leftovers()):
                break
            for at, _, job in world.calls:
                if job:
                    jobs.append((at + self.boot, job))
                else:
                    due = due or at + self.boot
            world.calls.clear()
            turn = min(t for t in (due, cron, *(t for t, _ in jobs)) if t is not None)
            if world.events and world.events[0][0] <= turn:
                world.step()
                continue
            world.now, cron = max(world.now, turn), max(world.now, turn) + self.every
            job = jobs.pop(0)[1] if jobs and jobs[0][0] <= world.now else None
            if due and due <= world.now:
                due = None  # one pass sees all that happened before it
            self.tick(job)
            world.advance(self.spend)
        return self

    def waits(self):
        """Minutes from a pull request's last own green check (at the head that landed) to the branch."""
        world, found = self.world, []
        for pr in world.pulls.values():
            if pr.batch or not pr.merged:
                continue
            ends = [j.ended for run in world.runs if run.sha == pr.head and run.event == "pull_request"
                    for j in run.jobs if j.conclusion == "SUCCESS" and j.job.name in world.names]
            found.append((pr.merged - max(ends, default=pr.merged)) / 60)
        return sorted(found)


def random_day(root, seed):
    """A day of lit's own queue drawn from `seed`: how it is set up, what goes wrong and what people do."""
    rng = random.Random(seed)
    minutes, flake = rng.choice([4, 10, 20]), rng.choice([0, 0, 0.03, 0.08])
    context, jobs = rng.choice([
        ("job:test", (Job("test", 60 * minutes, flake=flake),)),
        ("job:test", (Job("test", 60 * minutes, flake=flake), Job("docs", 60))),
        ("job:all-green", (Job("build", 120), Job("test", 60 * minutes, needs=("build",), flake=flake),
                           Job("all-green", needs=("build", "test"), collects=True))),
        # Documents need no test, and `title` finds none on a batch.
        ("workflow:CI", (Job("changes", 10, blind=True), Job("title", 5, blind=True, breaks=crowd),
                         Job("test", 60 * minutes, needs=("changes",), when=code, flake=flake))),
    ])
    documents = context == "workflow:CI"
    settings, options = rng.choice([pull, dispatch])(*jobs)
    options = [*options, *["--pr-check", "title"] * documents]
    options = [*options, *rng.choice([[], [], ["--land", "merge"], ["--land", "squash"]]),
               *rng.choice([[], [], ["--stack-depth", str(rng.randint(0, 2))]]),
               *rng.choice([[], [], ["--no-early-boarding"]]), *rng.choice([[], ["--max-batch", rng.choice(["2", "auto"])]])]
    trouble = rng.random() < 0.4
    required = "test" if documents else context.partition(":")[2]
    world = World(root, **settings, seed=seed, required=(required,), unknown=rng.randint(0, 3),
                  faults=0.02 * trouble, lost=0.03 * trouble, moved=0.1 * trouble)
    if documents:
        world.names, world.sometimes, world.aside = ("changes",), dict(test=code), ("title",)
    day = Day(world, "--context", context, *options, every=900, fix_after=rng.choice([300, 1800]))
    if rng.random() < 0.3:
        day.chaos = lambda: rng.choice([{}, {}, dict(kill_at=rng.randint(1, 20)), dict(kill_push=1), dict(twin=True)])
    hours, count = rng.choice([1, 2, 3]), rng.randint(3, 12)

    def act(n, what):
        pr = world.pulls.get(n)
        if pr is None or pr.state != "OPEN":
            return
        if what == "push":
            world.push(n, "good", update=rng.random() < 0.5)
        elif what == "unlabel":
            world.label(n, off=True)
            world.at(1200, lambda: pr.state != "MERGED" and world.label(n))
        elif what == "draft":
            world.drafted(n)
            world.at(1200, world.finished, n)
        elif what == "close":
            world.drop(n, rng.choice([None, 1200]))
        elif what == "approved":
            pr.approved = False
            world.at(1200, setattr, pr, what, True)
            world.at(1201, world.wake, "a review")
        elif what == "threads":
            pr.threads.append("why?")
            world.at(1200, pr.threads.clear)
    for i in range(count):
        other = rng.randint(1, count)
        words = ["good", "bad", f"clash {other}", f"hang {other}", "document"]
        word = rng.choices(words, [80, 8, 8, 4, 60 * documents])[0]
        at, files = rng.uniform(0, hours * 3600), {"shared.txt": f"{i}\n"} if rng.random() < 0.1 else None
        if rng.random() < 0.3:  # labelled some time after it was opened
            def later(word=word, files=files, wait=rng.uniform(60, 2400)):
                n = world.open(word, files=files, ready=False)
                world.at(wait, lambda: world.pulls[n].state != "MERGED" and world.label(n))
            world.at(at, later)
        else:
            day.arrive(at, word, files=files)
        if rng.random() < 0.3:
            what = rng.choice(["push", "unlabel", "draft", "approved", "close", "threads"])
            world.at(rng.uniform(at, (hours + 1) * 3600), act, rng.randint(1, count), what)
    for i in range(rng.choice([0, 0, 1, 2])):
        world.at(rng.uniform(0, hours * 3600), world.push_main, {f"notes/{i}": "x\n"})
    return day, hours


HELD, DONE = "lit does not land this pull request yet", "lit is done with this pull request"  # how comments begin


@unittest.skipUnless(os.environ.get("LIT_BIN"), "drives the lit binary")
class LandingDays(unittest.TestCase):
    def day(self, setting, *options, context="job:test", **knobs):
        settings, chosen = setting
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        world = World(tmp.name, **settings)
        self.addCleanup(world.close)
        return Day(world, "--context", context, *chosen, *options, **knobs)

    def check(self, day):
        world = day.world
        tail = "\n".join(f"[{t - 1_700_000_000:.0f}s exit {c}] {out}" for t, c, out in day.log[-6:])
        self.assertEqual(world.problems, [], tail)
        self.assertEqual(self.open_pulls(world), [], tail)
        self.assertEqual(world.leftovers(), [], tail)
        if world.landings and world.landings[-1]["ours"]:  # also where GitHub stopped half way
            self.assertTrue(world.proven(), tail)

    def open_pulls(self, world):
        return [n for n, pr in world.pulls.items() if pr.state == "OPEN" and not pr.batch]

    def said(self, day):
        return "\n".join(out for _, _, out in day.log)

    def notes(self, world, n):
        return [world.comments[i - 1] for i in world.pulls[n].comments]

    def stuck(self, day, pushed=True):
        """What lit says in the end about a pull request that it cannot land, whose head is not up to
        date with the branch if someone `pushed`."""
        world = day.world
        day.arrive(0)
        if pushed:
            world.push_main({"notes": "x\n"})
            world.open(onto=world.git("rev-parse", "main^"))
        day.play(1, settle=0)
        _, code, out = day.log[-1]
        self.assertEqual((code, [landing for landing in world.landings if landing["ours"]]), (1, []), out)
        return out

    def busy_day(self, day, seed, hours=2, count=8):
        rng = random.Random(seed)
        for i in range(count):
            day.arrive(rng.uniform(0, hours * 3600), "bad" if i == 3 else "clash 3" if i == 6 else "good")
        self.check(day.play(hours))

    def test_a_day_through_githubs_merge_queue(self):
        self.busy_day(self.day(github()), 1)

    def test_a_day_of_lits_own_queue(self):
        self.busy_day(self.day(pull()), 2)

    def test_a_day_with_nothing_but_the_workflow_token(self):
        self.busy_day(self.day(dispatch()), 3)

    def test_a_pass_right_after_the_branch_moved_takes_whoever_is_ready(self):
        """After each push to the branch GitHub needs some seconds to say again whether a pull request can be
        merged. A pass in these seconds has to wait for that: nothing else wakes lit for hours here."""
        for setup, seconds in (github, 2100), (dispatch, 1500):
            with self.subTest(setup.__name__):
                day = self.day(setup(unknown=3), every=12 * 3600)
                world = day.world
                for n in 1, 2, 3:
                    world.open(ready=False)
                    world.at(700, world.label, n)
                world.at(701, world.push_main, {"notes": "x\n"})
                self.check(day.play(1, settle=0))
                for n in 1, 2, 3:
                    self.assertLess(world.pulls[n].merged - START, seconds, n)

    def test_the_log_says_what_a_failed_batch_waits_for(self):
        """A quick job fails for #1 and #2 together while their own long tests still run, which may show whose
        fault it is."""
        day = self.day(dispatch(Job("lint", 60), Job("test", 1200, blind=True)), context="workflow:CI")
        for seconds, word in (0, "good"), (10, "clash 1"), (300, "good"):
            day.arrive(seconds, word)
        self.check(day.play(2))
        self.assertIn("(1 of 1) with #1, #2: failed; waiting for the own checks of #1, #2.", self.said(day))

    def test_every_way_of_landing_that_the_benchmark_times_lands_everything(self):
        """benchmarks/landing_days.py. Where a pull request stays open, what it says about the others is worth little."""
        root = str(Path(__file__).resolve().parents[1])
        with patch.object(sys, "path", [root, *sys.path]):
            from benchmarks.landing_days import WAYS, play
        how = argparse.Namespace(pulls=8, hours=2, minutes=10, bad=0.2, clashing=0.2, flaky=0.1, builds=5)
        for way in WAYS:
            with self.subTest(way):
                waits, runs, problems = play(way, 3, how)
                self.assertEqual((len(waits), problems), (8, []))
                self.assertGreater(runs, 8)

    # Ahead of GitHub's merge queue

    TESTS = Workflow("CI", "ci.yml", (Job("test", 600, status="CI / tests"),), on=("pull_request", "merge_group"))

    def ahead(self, *others, ci=TESTS, required=("CI / tests",), every=300, **world):
        """A workflow posts a status that lit asks for. The `others` run for pull requests, those of batches too."""
        settings = dict(workflows=(ci, *others), queue=True, required=required, **world)
        options = "--direct-context", "CI / tests", "--direct-drift", "none", "--max-batch", "auto"
        return self.day((settings, options), context="CI / tests", every=every)

    def test_a_check_that_nobody_requires_stops_no_batch(self):
        """The title of a batch is not what this repository wants of one. GitHub would merge it all the same."""
        title = Workflow("Title", "title.yml", (Job("title", 10, blind=True, breaks=crowd),), on=("pull_request",))
        day = self.ahead(title)
        day.world.aside = ("title",)
        for i in range(12):
            day.arrive(i // 4 * 2400 + i)
        self.check(day.play(3))
        self.assertIn("has a check that has not passed, which main does not require.", self.said(day))
        self.assertEqual(day.world.comments, [])
        # Nobody was tested apart from the others for it, and no batch was started over.
        self.assertNotIn("failed", self.said(day))

    def test_a_check_that_nobody_requires_fails_by_chance(self):
        for seed in 1, 2:
            with self.subTest(seed=seed):
                browser = Workflow("Browser", "browser.yml", (Job("e2e", 400, flake=0.3),), on=("pull_request",))
                day = self.ahead(browser, seed=seed)
                day.world.aside = ("e2e",)
                rng = random.Random(seed)
                for i in range(14):
                    day.arrive(rng.uniform(0, 3 * 3600))
                self.check(day.play(3))

    def test_another_required_check_that_fails_only_on_a_batch_splits_it(self):
        """lit waits for a status of the tests. The branch requires a second workflow too, which #1 and #2 pass
        by themselves only."""
        lint = Workflow("Lint", "lint.yml", (Job("lint", 60),), on=("pull_request", "merge_group"))
        day = self.ahead(lint, ci=Workflow("CI", "ci.yml", (Job("test", 600, status="CI / tests", blind=True),),
                                           on=("pull_request", "merge_group")), required=("CI / tests", "lint"))
        world = day.world
        for i, word in enumerate(("good", "clash 1", "good", "good")):
            day.arrive(i, word)
        self.check(day.play(4))
        self.assertIn(": lint failed.", self.said(day))
        # One of the two goes back once the other has landed, and its author fixes it.
        self.assertEqual(sum("- Failed check: `lint`" in note for note in world.comments), 1, world.comments)
        self.assertEqual([self.notes(world, n) for n in (3, 4)], [[], []])

    def test_a_test_of_an_hour_and_a_half_is_not_taken_for_a_stalled_one(self):
        """#1 lands. #2 and #3 are tested together after that, and nothing begins or ends there for more than an
        hour. #4, which someone opened on the new main a little before, has passed when they are nearly done."""
        day = self.ahead(ci=Workflow("CI", "ci.yml", (Job("test", 5400, status="CI / tests"),),
                                     on=("pull_request", "merge_group")))
        world = day.world
        world.open()
        for n in 2, 3:
            world.open(ready=False)
            world.at(7200, world.label, n)
        day.arrive(6100)
        self.check(day.play(6))
        self.assertEqual([landing["pulls"] for landing in world.landings], [[1], [2, 3], [4]])

    def test_a_batch_that_nobody_tests_any_more_is_tested_again(self):
        """GitHub loses the run for a batch, or someone cancels it: its status is never posted, or stays pending."""
        for fate in "lost", "cancelled":
            with self.subTest(fate):
                day = self.ahead()
                world, spread, post, hit = day.world, day.world.spread, day.world.post, []

                def meet(run):
                    if run.branch.startswith("codex/ci/") and not hit:
                        hit.append(run.id)
                        if fate == "lost":
                            world.lost_runs.add(run.id)
                        else:
                            world.at(100, world.cancel, run)
                    spread(run)
                world.spread = meet
                world.post = lambda run, ran, state: state == "CANCELLED" or post(run, ran, state)
                for i in range(6):
                    day.arrive(i // 3 * 600 + i)
                self.check(day.play(4))
                self.assertTrue(hit)
                self.assertEqual(self.said(day).count("Testing its PRs again."), 1, self.said(day))
                self.assertEqual(world.comments, [])

    def test_the_log_says_why_a_pull_request_is_held(self):
        """What is wrong is written on no page of GitHub: a job is no commit status, and a check that nobody
        requires still runs."""
        day = self.ahead(ci=Workflow("CI", "ci.yml", (Job("CI / tests"),), on=("pull_request", "merge_group")))
        day.arrive(0)
        day.play(1, settle=0)
        self.assertIn("no workflow of this repository posted the commit status `CI / tests` there, and a job of that "
                      "name is none (ask for one as `job:NAME`)", self.said(day))
        day = self.ahead(Workflow("Slow", "slow.yml", (Job("slow", 3000),), on=("pull_request",)))
        day.arrive(0)
        self.check(day.play(1))
        self.assertIn("(UNSTABLE: a check that the branch does not require has failed or is not over yet)",
                      self.said(day))

    # GitHub merges

    def test_a_day_of_merge_commits_made_by_github(self):
        day = self.day(dispatch(moved=0.2), "--land", "merge")
        self.busy_day(day, 4)
        merges = [pr.merge_commit for pr in day.world.pulls.values() if not pr.batch]
        self.assertTrue(all(len(day.world.git("rev-list", "--parents", "-1", m).split()) == 3 for m in merges))

    def test_a_day_of_squashed_merges(self):
        day = self.day(dispatch(rules=("required_linear_history", "pull_request")), "--land", "squash")
        self.busy_day(day, 5)
        self.assertEqual(day.world.git("rev-list", "--merges", "main"), "")

    def test_a_push_in_the_middle_of_a_landing_stops_it(self):
        """GitHub has merged #1 and #2 when someone pushes what #3 does not go with. GitHub merges #3 on
        top of that all the same, or says that the branch was modified."""
        for refuses in False, True:
            with self.subTest(refuses=refuses):
                day = self.day(dispatch(), "--land", "squash")
                world, pull, pushed = day.world, day.world.pull, []

                def merging(method, pr, parts, body):
                    if parts != ["merge"] or pushed or pr.unknown or pr.number != (3 if refuses else 2):
                        return pull(method, pr, parts, body)
                    answer = pull(method, pr, parts, body) if not refuses else (
                        405, dict(message="Base branch was modified. Review and try the merge again."))
                    pushed.append(world.push_main({"changes/99": "good\n"}))
                    return answer
                world.pull = merging
                for i in range(5):
                    day.arrive(i, "clash 99" if i == 2 else "good")
                self.check(day.play(1))
                self.assertEqual(world.git("log", "--format=%s", "main").splitlines()[-4:],
                                 ["pushed by hand", "#2", "#1", "base"])

    def test_a_landing_waits_for_github_to_work_out_what_can_be_merged(self):
        """After each merge it does so again for all that are open, and says that it cannot merge one until it
        knows."""
        for unknown in 4, 8, 40:
            with self.subTest(unknown):
                day = self.day(dispatch(), "--land", "squash")
                world = day.world
                for i in range(4):
                    day.arrive(i)
                world.at(600, setattr, world, "unknown", unknown)
                day.play(3, settle=0)
                self.assertEqual((self.open_pulls(world), world.problems), ([], []))
                self.assertNotIn("does not merge it", self.said(day))
                times = {pr.merged for pr in world.pulls.values()}
                self.assertEqual(len(times), 1 if unknown < 40 else 4, sorted(times))

    def test_a_landing_that_stops_half_way_is_tested_and_deployed(self):
        """The author of #3 pushes once GitHub has merged #2."""
        settings, chosen = dispatch()
        deploy = Workflow("Deploy", "deploy.yml", (Job("deploy", 60),), on=("workflow_dispatch",))
        settings["workflows"] += (deploy,)
        day = self.day((settings, chosen), "--after", "deploy.yml", "--land", "merge")
        world, seen = day.world, []

        def push(method, raw, query):
            if world.pulls and world.pulls[2].state == "MERGED" and not seen:
                world.push(3, "hang 3")  # so that nothing lands on top of it
                world.refused = True
                seen.append(world.main)
        world.after = push
        for i in range(3):
            day.arrive(i)
        day.play(1, settle=0)
        self.assertEqual((world.main, self.open_pulls(world), world.problems), (seen[0], [3], []))
        self.assertTrue(world.proven())
        self.assertIn(world.main, [run.sha for run in world.runs if run.workflow is deploy])

    # Things die and get lost

    def test_a_day_on_which_most_passes_die(self):
        rng = random.Random(6)
        day = self.day(pull(faults=0.02, lost=0.02), every=600)
        day.chaos = lambda: rng.choice([{}, dict(kill_at=rng.randint(1, 12)), dict(kill_push=1), dict(kill_push=2)])
        self.busy_day(day, 6)

    def test_a_day_of_squashed_merges_on_which_most_passes_die(self):
        rng = random.Random(7)
        settings, chosen = dispatch(faults=0.02, lost=0.05)
        deploy = Workflow("Deploy", "deploy.yml", (Job("deploy", 60),), on=("workflow_dispatch",))
        settings["workflows"] += (deploy,)
        day = self.day((settings, chosen), "--land", "squash", "--after", "deploy.yml", every=600)
        day.chaos = lambda: rng.choice([{}, dict(kill_at=rng.randint(1, 16)), dict(kill_push=1)])
        self.busy_day(day, 7)
        self.assertEqual([run.sha for run in day.world.runs if run.workflow is deploy][-1], day.world.main)

    def test_two_passes_at_once_do_everything_once(self):
        day = self.day(dispatch())
        day.chaos = lambda: dict(twin=True)
        self.busy_day(day, 8, count=6)
        tested = [run.sha for run in day.world.runs if run.event == "workflow_dispatch"]
        self.assertEqual(len(tested), len(set(tested)))

    def test_branches_that_someone_deletes_are_made_again(self):
        """A clean-up of old branches takes those of lit along, in the middle of a test."""
        for prefix in "refs/heads/lit/flight", "refs/heads/lit":
            with self.subTest(prefix):
                day = self.day(dispatch())
                world = day.world

                def clean():
                    self.assertTrue(world.refs("refs/heads/lit/flight"))
                    for ref in world.refs(prefix):
                        world.git("update-ref", "-d", ref)
                for i in range(3):
                    day.arrive(i)
                world.at(300, clean)
                self.check(day.play(1))

    def test_a_record_that_cannot_be_pushed_is_called_out_and_no_comment_is_repeated(self):
        """An administrator protects every branch at 0:50. #3 has an open review thread."""
        day = self.day(dispatch(), every=900)
        world, refusal = day.world, day.world.remote / "refuse-lit"
        day.arrive(0)
        day.arrive(5)
        said = "GH013: Repository rule violations found for refs/heads/lit/train/main.\n"
        world.at(3000, refusal.write_text, said)
        world.at(3100, lambda: world.pulls[world.open()].threads.append("why?"))
        day.play(5, settle=0)
        _, code, out = day.log[-1]
        self.assertEqual((code, self.open_pulls(world)), (1, [3]), out)
        self.assertIn("Exclude `refs/heads/lit/**/*`", out)
        self.assertLessEqual(len(self.notes(world, 3)), 1)
        refusal.unlink()
        day.play(1, settle=0)
        world.pulls[3].threads.clear()
        self.check(day.play(1))
        self.assertEqual(len(self.notes(world, 3)), 1)

    # What a green check is worth

    def test_a_check_that_was_skipped_lands_nothing_by_itself(self):
        """CI passes over drafts, or over labels that it does not know. GitHub shows both as passed."""
        done = lambda world, tree: code(world, tree) and not any(pr.draft for pr in world.pulls.values())
        drafts = Job("test", when=done, says="needs.changes.outputs.code == 'true' && !github.event.pull_request.draft")
        for draft, before in (True, ()), (True, ("document",)), (True, ("document", "good")), (False, ()):
            with self.subTest(draft=draft, before=before):
                settings, chosen = dispatch(*[drafts, Job("lint", 60, blind=True)] * draft, required=())
                settings["workflows"][0].labels = not draft
                day = self.day((settings, chosen), "--land", "squash", context="workflow:CI")
                world, n, at = day.world, len(before) + 1, 3600 * len(before)
                world.names = ("lint",) if draft else ("test",)
                for i, word in enumerate(before):
                    day.arrive(3600 * i, word)
                day.arrive(at, "bad", draft=draft, ready=False)
                if draft:
                    world.at(at + 900, world.finished, n)
                world.at(at + 900, world.label, n)
                self.check(day.play(at / 3600 + 1))
                # Its failed check shows where CI only skipped the label.
                self.assertEqual(sum("sent this pull request back" in c for c in self.notes(world, n)), draft)

    def test_what_another_app_passed_over_was_not_tested(self):
        """It says so of a draft, or of a pull request that lit's App opened for a batch."""
        draft = lambda world, tree: not any(pr.draft for pr in world.pulls.values())
        batch = lambda world, tree: not any(pr.batch and pr.state == "OPEN" for pr in world.pulls.values())
        ci = Workflow(jobs=(Job("lint", 30, blind=True),))
        for idle in "SKIPPED", "NEUTRAL":
            for when, kind, landed, n, said in [
                (draft, "pull", [2], 1, "sent this pull request back"),
                # The app tested #1 on the tip of the branch, which is all there is to test.
                (batch, "pull", [1], 2, "passed without `circle`, which had to be part of it"),
                (draft, "dispatch", [], 1, "passed without `circle`, which had to be part of it"),
            ]:
                with self.subTest(said, idle=idle, kind=kind):
                    app = Workflow("App", "", (Job("circle", 400, when=when, idle=idle),), on=("pull_request",), app=8329)
                    setting = pulling(ci, app, required=()) if kind == "pull" else calling(dict(ci=ci), app, required=())
                    day = self.day(setting, "--context", "check:circle", context="workflow:CI", fix_after=10**7, every=600)
                    world, world.names = day.world, ("lint", "circle")
                    world.open("bad" if when is draft else "good", draft=when is draft, ready=False)
                    world.open("clash 1", ready=False)
                    world.at(900, world.finished, 1)
                    world.at(910, world.label, 1)
                    world.at(910, world.label, 2)
                    day.play(1.5, settle=0)
                    self.assertEqual(([m for landing in world.landings for m in landing["pulls"]], world.problems), (landed, []))
                    self.assertIn(said, self.notes(world, n)[0])

    def test_a_run_for_another_branch_says_nothing(self):
        """Two pull requests have one head: #1 into main, where it fails, and #2 into develop, which has what it
        needs. That one is merged, or closed: then GitHub does not name it any more with that commit."""
        alone = lambda world, tree: holds(world, tree, "uses") and not holds(world, tree, "used")
        for kind, end in (pull, "MERGED"), (dispatch, "MERGED"), (pull, "CLOSED"), (dispatch, "CLOSED"), (dispatch, "OPEN"):
            with self.subTest(kind.__name__, end=end):
                day = self.day(kind(Job("test", breaks=alone)), "--land", "squash")
                world = day.world
                world.git("update-ref", "refs/heads/develop", world.commit(world.main, {"used": "x\n"}, "only there"))
                world.open(files={"uses": "x\n"}, ready=False)

                def second():
                    first = world.pulls[1]
                    world.pulls[2] = type(first)(2, first.branch, first.head, base="develop", opened=world.now)
                    world.test(world.pulls[2])
                world.at(120, second)
                world.at(1000, lambda: setattr(world.pulls[2], "state", end))
                world.at(1200, world.label, 1)
                day.play(2, settle=0)
                self.assertEqual((world.landings, world.problems), ([], []))
                self.assertIn("sent this pull request back", self.notes(world, 1)[0])

    def test_a_job_that_is_still_to_come_is_waited_for(self):
        """Lint has a quick job `test`. That of CI needs `build`, and does not show before that is done."""
        ci = Workflow(jobs=(Job("build", 300, blind=True), Job("test", needs=("build",))))
        lint = Workflow("Lint", "lint.yml", (Job("test", 60, blind=True),))
        for kind, setting in dict(pull=pulling(ci, lint), dispatch=calling(dict(ci=ci, lint=lint))).items():
            for behind in False, True:
                with self.subTest(kind, behind=behind):
                    day = self.day(setting, "--land", "squash")
                    world, tree = day.world, day.world.tree(day.world.main)
                    day.arrive(0, "bad")
                    if behind:
                        world.at(5, world.push_main, {"notes": "x\n"})
                    world.names = ()  # Lint's says nothing about the code
                    self.check(day.play(1))
                    self.assertTrue(world.passes(world.main))
                    self.assertEqual(self.notes(world, 1), [])  # its own check failed, which its page shows

    def test_a_job_that_was_skipped_because_another_failed_has_not_passed(self):
        """`test` needs `build / compile`, a job of a called workflow. #4 fails by itself, and #2 with #1."""
        jobs = Job("build / compile", 60), Job("test", needs=("build / compile",))
        for kind in pull, dispatch:
            with self.subTest(kind.__name__):
                day = self.day(kind(*jobs))
                for i, word in enumerate(["good", "clash 1", "good", "bad"]):
                    day.arrive(10 * i, word)
                self.check(day.play(2))
                order = [n for landing in day.world.landings for n in landing["pulls"]]
                self.assertEqual(set(order[:2]), {1, 3})

    def test_a_green_job_does_not_hide_a_red_one_of_the_same_name(self):
        """Another workflow, or another job of the same one, reports `build` without looking at the code."""
        build, blind = Job("build", 600), Job("build", 30, blind=True)
        one, other = Workflow(jobs=(build,)), Workflow(file="skip.yml", jobs=(blind,))
        settings = [pull(build, blind, required=("build",)), pull(blind, build, required=("build",)),
                    calling(dict(ci=one, skip=other), required=()), calling(dict(skip=other, ci=one), required=())]
        for i, setting in enumerate(settings):
            for context in "job:build", "workflow:CI":
                with self.subTest(context, i=i):
                    day = self.day(setting, context=context)
                    day.world.names = ("build",)
                    day.arrive(0, "bad")
                    day.arrive(5)
                    day.arrive(10, "clash 2")
                    self.check(day.play(1))

    def test_jobs_of_one_name_in_two_workflows_are_both_owed(self):
        """lit starts CI and Docs. Both have a job `build`, and CI's runs for pull requests only. A filter for
        paths can keep Docs from running for these two. If the calls do not show, as those of workflows in
        another repository do not, nothing tells whose job the one is that ran."""
        ci = Workflow(jobs=(Job("build", 300, events=("pull_request",)),))
        for when, shows in (None, True), (lambda world, tree: holds(world, tree, "docs/1"), True), (None, False):
            with self.subTest(filter=bool(when), shows=shows):
                docs = Workflow("Docs", "docs.yml", (Job("build", 60, blind=True),), when=when)
                setting = calling(dict(ci=ci, docs=docs), required=())
                if not shows:
                    setting[0]["lit"].calls = None
                day = self.day(setting, "--context", "workflow:Docs", context="workflow:CI")
                day.arrive(0)
                day.arrive(5, "clash 1")
                day.play(2, settle=0)
                self.assertEqual((day.world.landings, day.world.problems), ([], []))
                self.assertIn("`build` ran for it, but not in the test of batch", self.notes(day.world, 2)[0])

    def test_a_second_workflow_that_reports_for_documents_needs_no_test_of_its_own(self):
        """The branch requires `test`. CI has a filter for paths, and a second workflow with the opposite one
        passes in its place, as GitHub's documentation had it. lit starts CI alone."""
        ci = Workflow(jobs=(Job("test"),), when=code)
        stand_in = Workflow("CI", "ci-skip.yml", (Job("test", 5, idles=True),), when=lambda *at: not code(*at))
        for context in "job:test", "workflow:CI":
            with self.subTest(context):
                day = self.day(calling(dict(ci=ci), stand_in), context=context)
                for i, word in enumerate(["document", "good", "document", "bad", "document"]):
                    day.arrive(240 * i, word)
                self.check(day.play(2))
                for n in 1, 2, 3, 5:
                    self.assertEqual(self.notes(day.world, n), [])

    def test_a_required_test_that_moved_along_with_its_call_is_found_there(self):
        """The branch requires `test` and `e2e`. CI had both when #1 and #2 were tested. Then someone gives `e2e` a
        workflow of its own and has lit's call it. That tests the two just as well, so nobody has to update them."""
        test, e2e = Job("test", 120, blind=True), Job("e2e", 600)
        ci, own = Workflow(jobs=(test,)), Workflow("E2E", "e2e.yml", (e2e,), on=("pull_request",))
        for context, land in ("workflow:CI", "squash"), ("job:test", "push"):
            for word, landed in ("good", [1, 2]), ("clash 1", [1]):
                with self.subTest(context, land=land, word=word):
                    setting = calling(dict(ci=Workflow(jobs=(test, e2e))), required=("test", "e2e"))
                    day = self.day(setting, "--land", land, context=context, fix_after=10**7)
                    world, world.names = day.world, ("e2e",)
                    lit = calling(dict(ci=ci, e2e=own))[0]["lit"]

                    def move():
                        world.workflows[:] = [ci, own, lit]
                        world.push_main({f".github/workflows/{w.file}": w.text(called=w is not lit) for w in world.workflows})
                    for i, word in enumerate(["good", word]):
                        day.arrive(i, word, ready=False)
                        world.at(1500 + i, world.label, i + 1)
                    world.at(1200, move)
                    day.play(4, settle=0)
                    self.assertEqual(world.problems, [])
                    self.assertEqual([n for n, pr in world.pulls.items() if pr.state == "MERGED"], landed)

    def test_a_test_of_the_same_name_in_a_workflow_added_later_is_missed(self):
        """The branch requires `test`. lit starts Web, which has one. API has another, with a filter for paths or
        without, and only that finds out that #1 and #2 do not work together."""
        for when in None, lambda world, tree: True:
            for context in "job:test", "workflow:Web":
                with self.subTest(context, filter=bool(when)):
                    web = Workflow("Web", "web.yml", (Job("test", 120, blind=True),))
                    api = Workflow("API", "api.yml", (Job("test", 600),), on=("pull_request",), when=when)
                    day = self.day(calling(dict(web=web), api), "--land", "squash", context=context)
                    day.arrive(0)
                    day.arrive(30, "clash 1")
                    day.play(2, settle=0)
                    self.assertEqual((day.world.landings, day.world.problems), ([], []))
                    for n in 1, 2:
                        self.assertIn("a run of `lit.yml`, which does not call `api.yml`", self.notes(day.world, n)[0])

    def test_a_required_test_that_moved_to_another_workflow_is_missed(self):
        """The branch requires `test` and `e2e`. CI had both when #1 and #2 were tested. Then someone gives `e2e` a
        workflow of its own, that lit's does not call. Only `e2e` finds out that the two do not work together."""
        for context, land in ("workflow:CI", "squash"), ("job:test", "push"):
            with self.subTest(context, land=land):
                test, e2e = Job("test", 120, blind=True), Job("e2e", 600)
                own = Workflow("E2E", "e2e.yml", (e2e,), on=("pull_request",))
                setting = calling(dict(ci=Workflow(jobs=(test, e2e))), required=("test", "e2e"))
                day = self.day(setting, "--land", land, context=context)
                world, world.names = day.world, ("e2e",)

                def move():
                    world.workflows.append(own)
                    ci = Workflow(jobs=(test,)).text(called=True)
                    world.push_main({".github/workflows/ci.yml": ci, ".github/workflows/e2e.yml": own.text()})
                for i, word in enumerate(["good", "clash 1"]):
                    day.arrive(i, word, ready=False)
                    world.at(1500 + i, world.label, i + 1)
                world.at(1200, move)
                day.play(2, settle=0)
                self.assertEqual(([landing for landing in world.landings if landing["ours"]], world.problems), ([], []))
                for n in 1, 2:
                    self.assertIn("`e2e` ran for it, but not in the test of batch", self.notes(world, n)[0])

    def test_the_full_test_has_to_run_for_whatever_lands(self):
        """Pull requests get `fast`. `full` is the test of what lands, but it only runs in GitHub's queue."""
        for kind in pull, dispatch:
            with self.subTest(kind.__name__):
                jobs = Job("fast", 60), Job("full", 600, events=("merge_group",))
                setting = kind(*jobs, required=("fast",))
                day = self.day(setting, "--direct-context", "job:full", context="job:fast")
                world, world.names = day.world, ("full",)
                day.arrive(0)
                day.arrive(1800)
                day.arrive(1805)
                day.play(1, settle=0)
                self.assertEqual((world.landings, world.problems), ([], []))
                for n in 1, 2, 3:
                    self.assertIn("passed without `full`, which had to be part of it", self.notes(world, n)[0])
                for job in (job for flow in world.workflows for job in flow.jobs if job.name.endswith("full")):
                    job.events = None
                world.push_main({".github/workflows/ci.yml": setting[0]["workflows"][0].text(called=True)})
                self.check(day.play(1))
                self.assertEqual(self.notes(world, 1), [f"{DONE}: it has landed.\n"])

    def test_a_batch_waits_for_its_own_test_where_the_next_one_skipped_a_job(self):
        """`api` runs if the last commit changes api/. #1 needs it, and it fails with what someone pushed
        since. The flight on top adds a document, and is done first."""
        def touched(world, tree):
            run = next(run for run in reversed(world.runs) if run.tree == tree and not run.done)
            before = run.sha + "^1" if run.event == "workflow_dispatch" else world.git("merge-base", "main", run.sha)
            return "api/" in world.git("diff", "--name-only", before, run.sha)
        api = Job("api", 600, when=touched, breaks=lambda world, tree: holds(world, tree, "api/one", "lib/moved"))
        day = self.day(dispatch(Job("lint", 60), api, required=()), "--land", "squash", context="workflow:CI")
        world, world.names = day.world, ("lint",)
        world.open(files={"api/one": "x\n"}, ready=False)
        world.at(900, world.push_main, {"lib/moved": "x\n"})
        world.at(1000, world.label, 1)
        day.arrive(1090)
        day.play(2, settle=0)
        self.assertEqual((world.problems, self.open_pulls(world)), ([], [1]))
        self.assertFalse(holds(world, world.main, "api/one"))
        self.assertIn("Failed check: `flight / api`", self.notes(world, 1)[0])

    def test_a_pull_request_that_github_blocks_does_not_land_behind_another(self):
        """A rule that lit cannot read blocks #3. GitHub forgets what it said of a pull request each time
        the branch moves."""
        for seed in range(3):
            with self.subTest(seed=seed):
                day = self.day(pull(rules=("code_scanning",), seed=seed))
                world, world.blocks = day.world, {3}
                for delay in 0, 60, 90:
                    day.arrive(delay)
                day.play(1, settle=0)
                self.assertEqual((world.problems, self.open_pulls(world)), ([], [3]))
                self.assertIn("GitHub still blocks it", self.notes(world, 3)[0])

    def test_branches_that_must_be_up_to_date(self):
        """lit makes them so. But GitHub then does not say whether a rule that lit cannot read is broken."""
        self.busy_day(self.day(dispatch(strict=True)), 15, count=5)
        day = self.day(dispatch(strict=True, rules=("code_scanning",)))
        world, world.blocks = day.world, {1}
        day.arrive(0)
        world.at(5, world.push_main, {"notes": "x\n"})
        day.play(1, settle=0)
        self.assertEqual((world.problems, self.open_pulls(world)), ([], [1]))
        self.assertIn("asks for branches to be up to date before merging", self.notes(world, 1)[0])

    def test_a_broken_branch_is_nobodys_fault_where_ci_tests_only_what_changed(self):
        """`test` runs where more than documents changed. #1 passed it before someone broke the branch. A
        document that lands in between does not say that the branch passes."""
        jobs = Job("changes", 10, blind=True), Job("test", needs=("changes",), when=code)
        for kind in pull, dispatch:
            for document in False, True:
                with self.subTest(kind.__name__, document=document):
                    day = self.day(kind(*jobs, required=()), "--land", "squash", context="workflow:CI")
                    world, world.names = day.world, ("changes",)
                    world.open(ready=False)
                    world.at(700, world.push_main, {"changes/99": "bad\n"})
                    if document:
                        world.at(720, world.open, "document")
                    world.at(1000, world.label, 1)
                    world.at(9000, world.push_main, {"changes/99": "good\n"})
                    day.play(3)
                    told = len(world.problems)  # the document landed on a broken branch, and passed all that is for it
                    self.assertEqual((told, "never passed" in "".join(world.problems)), (document, document))
                    world.problems.clear()
                    self.check(day)
                    self.assertIn("The test of main by itself fails", self.said(day))
                    before = "".join(out for at, _, out in day.log if at < START + 9000)
                    self.assertNotIn("Nothing is wrong with main", before)
                    self.assertNotIn("sent this pull request back", "".join(world.comments))

    def test_a_job_that_collects_others_proves_nothing_about_those_it_did_without(self):
        """As above, and `ci-ok` is green where nothing went wrong. A document has it pass on the broken branch, and
        #1 fails it there, with `test`."""
        jobs = (Job("changes", 10, blind=True), Job("test", needs=("changes",), when=code),
                Job("ci-ok", needs=("changes", "test"), collects=True))
        for kind in pull, dispatch:
            for context in "job:ci-ok", "workflow:CI":
                with self.subTest(kind.__name__, context=context):
                    day = self.day(kind(*jobs, required=("ci-ok",)), "--land", "squash", context=context)
                    world, world.names = day.world, ()
                    world.open(ready=False)
                    world.at(700, world.push_main, {"changes/99": "bad\n"})
                    world.at(720, world.open, "document")
                    world.at(1000, world.label, 1)
                    world.at(9000, world.push_main, {"changes/99": "good\n"})
                    day.play(3)
                    self.assertEqual(len(world.problems), 1)  # the document, as above
                    world.problems.clear()
                    self.check(day)
                    self.assertIn("The test of main by itself fails", self.said(day))
                    self.assertNotIn("sent this pull request back", "".join(world.comments))

    def test_whoever_breaks_more_than_the_branch_does_goes_back(self):
        """The branch fails `links` by itself. #1 fails `test` on top of it, which the branch passes."""
        for kind in pull, dispatch:
            with self.subTest(kind.__name__):
                links = Job("links", 60, blind=True, breaks=lambda world, tree: holds(world, tree, "links/bad"))
                day = self.day(kind(Job("test"), links), "--land", "squash", context="workflow:CI", fix_after=10**6)
                world = day.world
                for word in "clash 9", "good":
                    world.open(word, ready=False)
                world.at(700, world.push_main, {"changes/9": "good\n", "links/bad": "x\n"})
                world.at(800, world.label, 1)
                world.at(5000, world.label, 2)
                day.play(3.9, settle=0)
                self.assertEqual((self.open_pulls(world), world.problems), ([1, 2], []))
                self.assertIn("sent this pull request back", self.notes(world, 1)[0])
                self.assertNotIn("sent this pull request back", "".join(self.notes(world, 2)))
                world.git("update-ref", "refs/heads/repair", world.main)
                repaired = world.git("commit-tree", world.tree("main^"), "-p", world.main, "-m", "Take that back")
                world.push_main(to=repaired)
                day.play(1.5, settle=0)
                self.assertEqual((self.open_pulls(world), world.problems), ([1], []))

    def test_a_pull_request_merged_by_hand_proves_nothing_about_the_branch(self):
        """#1 does not work with what someone pushed. A maintainer merges it while lit still tests that."""
        day = self.day(dispatch(), "--land", "squash")
        world = day.world
        for word in "clash 9", "good":
            world.open(word, ready=False)

        def by_hand():
            first = world.pulls[1]
            tree = world.merge(world.main, first.head)
            first.merge_commit = world.git("commit-tree", tree, "-p", world.main, "-m", "change 1 (#1)")
            world.push_main(to=first.merge_commit)
        world.at(720, world.push_main, {"changes/9": "good\n"})
        world.at(780, world.label, 1)
        world.at(1000, by_hand)
        world.at(1200, world.label, 2)
        world.at(9000, world.push_main, {"changes/1": "good\n"})
        self.check(day.play(3))
        self.assertIn("The test of main by itself fails", self.said(day))
        self.assertNotIn("sent this pull request back", "".join(world.comments))

    def test_a_push_just_before_githubs_last_merge_is_tested(self):
        """lit looks at the branch before each merge, but GitHub merges onto whatever that holds by then."""
        for count in 1, 2:
            with self.subTest(count):
                day = self.day(dispatch(), "--land", "squash")
                world, pull_, pushed = day.world, day.world.pull, []

                def merging(method, pr, parts, body):
                    if parts == ["merge"] and pr.number == count and not pushed and not pr.unknown:
                        pushed.append(world.push_main({"changes/99": f"clash {count}\n"}))
                        pr.unknown = 0  # GitHub had worked it out
                        world.refused = True  # what lands is not what was tested, and lit has to notice
                    return pull_(method, pr, parts, body)
                world.pull = merging
                for i in range(count):
                    day.arrive(i)
                world.at(3, world.push_main, {"notes": "x\n"})
                day.play(3, settle=0)
                self.assertEqual((self.open_pulls(world), world.problems), ([], []))
                self.assertIn("The test of main by itself fails", self.said(day))

    def test_a_forced_push_takes_the_short_cut_away(self):
        """#1 was tested on top of a commit that someone took back since. It does not work without that."""
        alone = lambda world, tree: holds(world, tree, "changes/1") and not holds(world, tree, "lib/helper")
        day = self.day(dispatch(Job("test", breaks=alone)))
        world, before = day.world, day.world.main
        world.push_main({"lib/helper": "x\n"})
        world.open(onto=before, ready=False)
        world.at(900, lambda: world.push_main(to=before))
        world.at(1000, world.label, 1)
        day.play(2, settle=0)
        self.assertEqual((world.main, world.problems), (before, []))
        self.assertIn("sent this pull request back", self.notes(world, 1)[0])

    def test_a_job_that_collects_others_does_not_say_that_all_of_them_ran(self):
        """#1 holds the tip of the branch and breaks it. `integration` was skipped for it, as it was a draft or
        since it only runs for batches, and `ci-ok` calls that good."""
        def ready(world, tree):
            return not any(pr.draft and world.merge(world.main, pr.head) == tree for pr in world.pulls.values())
        draft = dict(when=ready, says="!github.event.pull_request.draft")
        batch = dict(events=("workflow_dispatch", "merge_group"))
        for kind, how in (pull, draft), (dispatch, draft), (dispatch, batch):
            for context in "job:ci-ok", "workflow:CI":
                with self.subTest(kind.__name__, context=context, draft=how is draft):
                    jobs = (Job("lint", 60, blind=True), Job("integration", 600, **how),
                            Job("ci-ok", needs=("lint", "integration"), collects=True))
                    day = self.day(kind(*jobs, required=("ci-ok",)), context=context, fix_after=10**6)
                    world, world.names = day.world, ("integration",)
                    world.open("bad", ready=False, draft=how is draft)
                    if how is draft:
                        world.at(300, world.finished, 1)
                    world.at(310, world.label, 1)
                    day.play(1.5, settle=0)
                    self.assertEqual((world.landings, world.problems), ([], []))
                    self.assertIn("sent this pull request back", self.notes(world, 1)[0])

    # CI

    def test_jobs_that_depend_on_others_and_one_that_collects_them(self):
        jobs = (Job("build", 120), Job("test", needs=("build",)), Job("docs", 60, when=lambda world, tree: False),
                Job("all-green", needs=("build", "test", "docs"), collects=True))
        for kind in pull, dispatch:
            with self.subTest(kind.__name__):
                settings, chosen = kind(*jobs, required=("all-green",))
                self.busy_day(self.day((settings, chosen), context="job:all-green"), 9, count=5)

    def test_a_test_that_never_ends_holds_up_only_its_own_pull_request(self):
        day = self.day(dispatch())
        day.arrive(0)
        day.arrive(10, "hang 1")
        day.arrive(20)
        self.check(day.play(1))
        self.assertEqual(sum("its test gave no answer" in c for c in self.notes(day.world, 2)), 1)
        self.assertEqual(self.notes(day.world, 1) + self.notes(day.world, 3), [])

    def test_a_test_that_never_ends_goes_back_even_while_others_keep_landing(self):
        """#3 only hangs where #2 is in, and each time it has, something else lands at once."""
        day = self.day(dispatch())
        day.arrive(0)
        day.arrive(2400)
        day.arrive(2410, "hang 2")
        for i in range(20):
            day.arrive(3300 + 840 * i)
        self.check(day.play(5))
        self.assertEqual(sum("its test gave no answer" in c for c in self.notes(day.world, 3)), 1)
        self.assertFalse([n for n in day.world.pulls if n != 3 and self.notes(day.world, n)])
        back = next(t for t, _, out in day.log if "Sending #3 back" in out)
        self.assertLess(back - 1_700_002_400, 2.5 * 3600)

    def test_a_failure_of_the_branch_clears_nobody_whose_test_never_ends(self):
        """#3 hangs where #2 is in. Then the branch by itself fails once, by chance."""
        day = self.day(dispatch(), "--land", "squash")
        world, finish, unlucky = day.world, day.world.finish, []

        def chance(run, ran, end):
            held = {world.tree(landing["old"]) for landing in world.landings} | {world.tree(world.main)}
            if run.branch.startswith("lit/flight/") and run.tree in held and not ran.job.lit and not unlucky:
                end = "FAILURE"
                unlucky.append(run.id)
            finish(run, ran, end)
        world.finish = chance
        day.arrive(0)
        day.arrive(1200)
        day.arrive(1210, "hang 2")
        for i in range(8):
            day.arrive(6000 + 600 * i)
        self.check(day.play(6))
        self.assertIn("The test of main by itself fails", self.said(day))
        self.assertEqual(sum("its test gave no answer" in c for c in self.notes(world, 3)), 1)
        self.assertEqual(self.said(day).count(" gave no answer: "), 2)
        waited = {n: (pr.merged - pr.ready) / 60 for n, pr in world.pulls.items() if n != 3}
        self.assertLess(max(waited.values()), 90, waited)

    def test_a_test_may_take_as_long_as_it_does_whatever_landed_before(self):
        """CI takes 75 minutes, and a minute for documents. Someone adds a job of 75 minutes to a quick CI."""
        skips = Job("changes", 20), Job("test", 4500, needs=("changes",), when=code, idle="SKIPPED")
        quick = Job("test", 300), Job("e2e", 4500, later=True)
        for jobs in skips, quick:
            with self.subTest([job.name for job in jobs]):
                day = self.day(dispatch(*jobs), context="workflow:CI")
                world = day.world
                world.names = ("changes",) if jobs is skips else ("test",)
                day.arrive(0, "document" if jobs is skips else "good")

                def grow():
                    jobs[1].later = False
                    ci = next(flow for flow in world.workflows if flow.file == "ci.yml")
                    world.push_main({".github/workflows/ci.yml": ci.text(True)})
                if jobs is quick:
                    world.at(3000, grow)
                for i in range(10):
                    day.arrive(3600 + 1020 * i)
                self.check(day.play(4))
                self.assertEqual((world.comments, day.failed), ([], 0))
                self.assertFalse([out for _, _, out in day.log if "gave no answer" in out or "gives no answer" in out])
                waited = [(pr.merged - pr.ready) / 60 for n, pr in world.pulls.items() if n > 1]
                self.assertLess(max(waited), 180, waited)

    def test_a_test_that_takes_longer_than_lit_can_know_gets_more_time(self):
        """`e2e` runs for batches alone, so no pull request shows that it takes two and a half hours now
        instead of five minutes."""
        jobs = Job("test", 300), Job("e2e", 300, events=("workflow_dispatch",))
        day = self.day(dispatch(*jobs), "--direct-context", "job:e2e", "--no-early-boarding")
        world = day.world
        for i in range(6):
            day.arrive(3600 * (i // 2) + 60 * i)

        def slow():
            for job in [job for flow in world.workflows for job in flow.jobs if job.name.endswith("e2e")]:
                job.seconds = 9000
        world.at(1800, slow)
        self.check(day.play(3, settle=20))
        self.assertFalse([said for said in world.wrote if "sent this pull request back" in said])
        given_up = sum("gave no answer" in line for _, _, out in day.log for line in out.splitlines())
        self.assertLess(given_up, 5)

    def test_an_allowed_failure_stays_one_when_a_label_starts_the_workflow_again(self):
        """CI also starts for labels, and skips all its jobs then."""
        ci = Workflow(jobs=(Job("test"), Job("nightly", 60, may_fail=True, breaks=lambda *a: True)), labels=True)
        for setting in calling(dict(flight=ci)), pulling(ci):
            day = self.day(setting, context="workflow:CI", fix_after=10**6)
            for i in range(4):
                day.arrive(30 * i)
            self.check(day.play(1))
            self.assertEqual((day.world.comments, day.failed), ([], 0))

    def test_a_check_that_a_person_answers_holds_up_nobody_else(self):
        """The branch requires `visual`, from another App: two minutes for most, eight hours for #3 and #6."""
        def visual(seconds):
            return Workflow("Visual", "visual", (Job("visual", seconds, blind=True),), on=("pull_request",), app=999)
        ci = Workflow(jobs=(Job("test", 1800),))
        day = self.day(calling(dict(flight=ci), visual(120), required=("test", "visual")), "--land", "squash", context="workflow:CI")
        world, start = day.world, day.world.start

        def starting(event, sha, branch, *, tree=None, workflows=None):
            flows = world.workflows if workflows is None else workflows
            if branch in ("topic-3", "topic-6"):
                flows = [visual(8 * 3600) if flow.app == 999 else flow for flow in flows]
            return start(event, sha, branch, tree=tree, workflows=flows)
        world.start = starting
        day.arrive(0)
        for i in range(12):
            day.arrive(3600 + 900 * i)
        self.check(day.play(5))
        waited = {n: (pr.merged - pr.ready) / 60 for n, pr in world.pulls.items() if n not in (3, 6)}
        self.assertLess(max(waited.values()), 100, waited)
        self.assertEqual(sum("makes room for the others" in line for _, _, out in day.log for line in out.splitlines()), 2)

    def test_a_check_from_elsewhere_that_outlasts_the_test_of_a_batch_costs_no_more_tests(self):
        """The branch requires `visual`, from another App. That takes 45 minutes, and CI ten."""
        visual = Workflow("Visual", "visual", (Job("visual", 2700, blind=True),), on=("pull_request",), app=999)
        ci = Workflow(jobs=(Job("test", 600),))
        day = self.day(calling(dict(flight=ci), visual, required=("test", "visual")), "--land", "squash", context="workflow:CI")
        for i in range(16):
            day.arrive(720 * i)
        self.check(day.play(5))
        tested = [run for run in day.world.runs if run.event == "workflow_dispatch"]
        self.assertLess(len(tested), 23)
        waited = [(pr.merged - pr.ready) / 60 for pr in day.world.pulls.values()]
        self.assertLess(sum(waited) / len(waited), 65, waited)
        self.assertIn("boards later: `visual` takes about", "".join(out for _, _, out in day.log))

    def test_a_workflow_whose_end_does_not_wake_lit_is_named(self):
        """One that is required was added after `lit init`, or the test got another name."""
        extra = Workflow("Security", "security.yml", (Job("scan", 1200),), on=("pull_request",))
        about = "--pr-check", "security.yml/scan", "--land", "squash"
        for hears in ("CI",), ("CI", "Security"):
            setting = calling(dict(flight=Workflow()), extra, required=("test", "scan"))
            setting[0]["lit"].hears = hears
            day = self.day(setting, *about, context="workflow:CI")
            for i in range(3):
                day.arrive(60 + 7800 * i)
            self.check(day.play(7))
            said = [out for _, code, out in day.log if code]
            took = max(pr.merged - pr.ready for pr in day.world.pulls.values()) / 60
            if "Security" in hears:
                self.assertEqual(said, [])
                self.assertLess(took, 30)
            else:
                self.assertIn("#1 waits for `Security`, and nothing starts lit when that is over", said[0])
                self.assertIn("Add `Security` to `workflows` under `workflow_run` in .github/workflows/lit.yml.", said[0])
        setting = dispatch()
        setting[0]["lit"].hears = ("CI",)
        day = self.day(setting, context="workflow:CI")
        world, ci = day.world, day.world.workflows[0]

        def rename():
            ci.name = "Tests"
            world.push_main({".github/workflows/ci.yml": ci.text(True)})
        world.at(1800, rename)
        for i in range(3):
            day.arrive(60 + 4000 * i)
        self.check(day.play(3))
        said = [(at - START, out) for at, code, out in day.log if code]
        self.assertGreater(said[0][0], 1800)
        self.assertIn("No workflow on main is called `CI`, so nothing starts lit when the checks of #2 are over", said[0][1])

    def test_a_branch_that_stays_broken_is_tested_less_and_less_often(self):
        """It breaks on a Friday evening, while #2 waits, and is repaired after the weekend."""
        day = self.day(dispatch())
        world = day.world
        day.arrive(0)
        world.at(3600, world.push_main, {"changes/900": "bad\n"})
        world.at(3000, lambda: world.open(ready=False))
        world.at(4000, world.label, 2)
        world.at(60 * 3600, world.push_main, {"changes/900": "good\n"})
        day.fix_after = 10**6
        day.play(61, settle=1)
        self.assertEqual(self.open_pulls(world), [])
        self.assertLess(world.pulls[2].merged - START, 60.5 * 3600)
        spent = [run.created for run in world.runs if run.event == "workflow_dispatch" and run.created - START > 7200]
        self.assertLess(len(spent), 12)
        self.assertTrue(any("8 hours after the last time" in out for _, code, out in day.log if code))

    def test_what_a_collecting_job_waits_for_has_to_run_in_a_batch_too(self):
        """`ci-ok` passes where `integration` was skipped, as that is in a batch by its `if:`."""
        jobs = (Job("lint", 60, blind=True), Job("integration", events=("pull_request",)),
                Job("ci-ok", needs=("lint", "integration"), collects=True))
        for options in [], ["--pr-check", "integration"]:
            day = self.day(dispatch(*jobs, required=("ci-ok",)), *options, context="job:ci-ok")
            world = day.world
            world.names, day.fix_after = ("lint",), 10**6
            for i in range(2):
                day.arrive(i)
            day.play(1, settle=0)
            self.assertEqual(world.problems, [])
            if options:
                self.assertEqual(self.open_pulls(world), [])
            else:
                self.assertEqual(self.open_pulls(world), [1, 2])
                self.assertEqual(len(world.comments), 2)
                self.assertIn("`integration` ran for it, but not in the test of batch", world.comments[0])

    def test_a_matrix_that_a_label_run_skips_is_still_owed(self):
        """GitHub shows it as one skipped `test`. A batch skips it as well."""
        tests = Job("test (18)", 600, events=("pull_request",)), Job("test (20)", 600, events=("pull_request",))
        ci = Workflow(jobs=(Job("labels", 5, blind=True), *tests), labels=True)
        day = self.day(calling(dict(flight=ci), required=()), context="workflow:CI")
        world, plan = day.world, day.world.plan

        def planned(workflow, tree):
            jobs = plan(workflow, tree)
            if workflow.file == "ci.yml" and jobs and all(job.events == ("labeled",) for job in jobs):
                return [Job("labels", 5, blind=True), Job("test", events=("labeled",))]
            return jobs
        world.plan, world.names, day.fix_after = planned, ("labels",), 10**6
        for i in range(2):
            day.arrive(i, ready=False)
            world.at(900 + i, world.label, i + 1)
        day.play(1, settle=0)
        self.assertEqual((self.open_pulls(world), world.problems), ([1, 2], []))
        self.assertIn("`test (18)` ran for it, but not in the test of batch", world.comments[0])

    def test_an_exception_with_a_star_lifts_no_required_check(self):
        """`Check *` was meant for the title and the size of a pull request, and `Check types` is a test."""
        about = Job("Check title", 5, blind=True, events=("pull_request",))
        jobs = Job("Build", blind=True), Job("Check types"), about
        for kind in dispatch, pull:
            day = self.day(kind(*jobs, required=("Build", "Check types")), "--pr-check", "Check *", context="workflow:CI")
            world = day.world
            world.names = ("Build", "Check types")
            day.arrive(0)
            day.arrive(1, "clash 1")
            day.arrive(2)
            self.check(day.play(2))
            self.assertEqual(sum("sent this pull request back" in said for said in world.wrote), 1)
        day = self.day(dispatch(*jobs, required=("Build", "Check title")), "--pr-check", "Check *", context="workflow:CI")
        day.arrive(0)
        day.arrive(1)
        day.play(1, settle=0)
        self.assertIn("`--pr-check`, or `pr-checks` in its workflow, by its whole name since the branch requires it", day.world.comments[0])

    def test_a_required_job_that_only_githubs_queue_runs_stops_lit(self):
        """lit took over from that queue by hand, and GitHub takes a skipped job for one that passed."""
        for kind, event in (dispatch, "workflow_dispatch"), (pull, "pull_request"):
            jobs = Job("test"), Job("e2e", 600, events=("merge_group",))
            day = self.day(kind(*jobs, required=("test", "e2e")))
            day.arrive(0)
            day.play(1, settle=0)
            self.assertEqual((self.open_pulls(day.world), day.world.problems), ([1], []))
            self.assertIn("A batch has to pass `e2e`, and by an `if:` in ci.yml that job only runs for GitHub's merge queue", day.log[-1][2])
            self.assertIn(f"Let it run for `{event}` too.", day.log[-1][2])

    def test_a_check_that_a_step_reports_itself_counts_as_any_other(self):
        """A test reporter creates `Test Results` with the workflow's token. The job around it passes."""
        name = "Test Results"
        jobs = Job("test", 600, blind=True), Job(name, 1, needs=("test",), may_fail=True, later=True)
        for kind in dispatch, pull:
            day = self.day(kind(*jobs, required=(name,)), context="workflow:CI")
            world, plan, check, actions = day.world, day.world.plan, day.world.check_run, day.world.actions

            def shown(run, ran, check=check):
                node = check(run, ran)
                if ran.job.name.endswith(name):
                    node.update(name=name, detailsUrl=f"https://github.com/{REPO}/runs/{ran.id}")
                return node

            def listed(method, parts, asked, body, actions=actions):
                code, answer = actions(method, parts, asked, body)
                if parts[-1] == "jobs":
                    answer = dict(jobs=[job for job in answer["jobs"] if not job["name"].endswith(name)])
                return code, answer
            world.plan = lambda flow, tree, plan=plan: [j for j in flow.jobs if j in plan(flow, tree) or j.name.endswith(name)]
            world.check_run, world.actions, world.aside = shown, listed, (name,)
            for i, word in enumerate(["good", "clash 1", "good"]):
                day.arrive(i, word)
            self.check(day.play(3))
            self.assertEqual(sum("sent this pull request back" in said for said in world.wrote), 1)

    def test_a_job_that_only_runs_for_pull_requests_is_called_out(self):
        day = self.day(dispatch(Job("test"), Job("lint", 60, events=("pull_request",))), "--context", "job:lint")
        world = day.world
        day.arrive(0)
        day.arrive(10)
        day.play(1, settle=0)
        said = "`lint` ran for it, but not in the test of batch"
        self.assertEqual((world.landings, [code for _, code, out in day.log if code]), ([], [1]))
        self.assertIn(said, next(out for _, code, out in day.log if code))
        for n in 1, 2:
            [note] = self.notes(world, n)
            self.assertIn(said, note)
            self.assertIn("`--pr-check`", note)

    def test_a_check_about_the_pull_request_itself_is_not_missed_on_a_batch(self):
        """The branch requires `title`, and a batch has none to check."""
        jobs = Job("test"), Job("title", 5, events=("pull_request",))
        for context in "job:test", "workflow:CI":
            with self.subTest(context):
                day = self.day(dispatch(*jobs, required=("test", "title")), "--pr-check", "title", context=context)
                self.busy_day(day, 14, count=5)

    def test_a_test_with_the_name_of_a_check_about_the_pull_request_counts(self):
        """The branch requires `lint`, which looks at a title. CI calls a workflow with a `lint` for the code,
        and #2 fails that where #1 is in."""
        python = Workflow("Python", "python.yml", (Job("lint", 60),), on=())
        ci = Workflow(jobs=(Job("test"), Job("python / lint", 60, breaks=met)), calls=dict(python=python))
        title = Workflow("Title", "title.yml", (Job("lint", 5, blind=True),), on=("pull_request",))
        for kind, setting in dict(pull=pulling(ci, title, required=("test", "lint")),
                                  dispatch=calling(dict(ci=ci), title, required=("test", "lint"))).items():
            with self.subTest(kind):
                day = self.day(setting, "--pr-check", "lint", context="workflow:CI")
                for i, word in enumerate(["good", "good 1", "good"]):
                    day.arrive(30 * i, word)
                self.check(day.play(2))
                shown = "ci / python / lint" if kind == "dispatch" else "python / lint"
                self.assertIn(f"Failed check: `{shown}`", self.notes(day.world, 2)[0])
                self.assertEqual(self.notes(day.world, 1) + self.notes(day.world, 3), [])

    def test_a_check_about_the_pull_request_stands_for_all_jobs_made_of_it(self):
        """`look` has a matrix and `preview` calls a workflow. #1 fails one of these, and then waits."""
        ugly = lambda world, tree: ["good", "ugly"] in world.words(tree).values()
        only = dict(events=("pull_request",))
        for look, said in ("look (%s)", "look"), ("look with %s", "ci.yml/look with *"):
            with self.subTest(said):
                jobs = (Job("test"), Job(look % "chrome", 60, **only), Job(look % "safari", 60, breaks=ugly, **only),
                        Job("preview / deploy", 30, **only), Job("preview / link", 5, needs=("preview / deploy",), **only))
                day = self.day(dispatch(*jobs), "--pr-check", said, "--pr-check", "preview", context="workflow:CI")
                for i in range(4):
                    day.arrive(30 * i, "good" if i else "good ugly")
                self.check(day.play(2))
                order = [n for landing in day.world.landings for n in landing["pulls"]]
                self.assertEqual((order[-1], day.world.comments), (1, []))

    def test_a_check_about_the_pull_request_may_fail_in_a_batch(self):
        """`title` runs for a batch too, and finds none there."""
        for kind in pull, dispatch:
            for land in [], ["--land", "squash"]:
                with self.subTest(kind.__name__, land=land):
                    day = self.day(kind(Job("test"), Job("title", 5, blind=True, breaks=crowd)), *land,
                                   "--pr-check", "title", context="workflow:CI")
                    world, world.aside = day.world, ("title",)
                    for i in range(4):
                        day.arrive(20 * i)
                    self.check(day.play(1))
                    self.assertEqual("".join(world.comments), "")
                    ends = [ran.conclusion for ran in world.jobs if ran.job.name.endswith("title")]
                    self.assertIn("FAILURE", ends)

    def test_an_exception_can_be_for_one_workflow_alone(self):
        """CI and Title each have a `lint`. The one of CI looks at the code, and #2 fails it where #1 is in."""
        ci = Workflow(jobs=(Job("test"), Job("lint", 60, breaks=met)))
        title = Workflow("Title", "title.yml", (Job("lint", 5, blind=True, events=("pull_request",)),), on=("pull_request",))
        for kind, setting in dict(pull=pulling(ci, title), dispatch=calling(dict(ci=ci, title=title))).items():
            with self.subTest(kind):
                day = self.day(setting, "--pr-check", "title.yml/lint", context="workflow:CI")
                for i, word in enumerate(["good", "good 1", "good"]):
                    day.arrive(30 * i, word)
                self.check(day.play(2))
                self.assertIn(f"Failed check: `{'ci / ' * (kind == 'dispatch')}lint`", self.notes(day.world, 2)[0])
                self.assertEqual(self.notes(day.world, 1) + self.notes(day.world, 3), [])

    def test_a_pull_request_that_ci_does_not_run_for_is_tested_in_its_batch(self):
        """CI has a path filter, and #2 and #4 only change a document."""
        def other(world, tree):
            files = [world.git("ls-tree", "--name-only", t, "--", "docs/") for t in (tree, world.main)]
            return files[0] == files[1]
        settings, chosen = calling(dict(flight=Workflow(when=other)), required=())
        for early in ("--no-early-boarding", "--stack-depth", "0"), ():
            with self.subTest(early=early):
                day = self.day((settings, chosen), *early, context="workflow:CI", every=600)
                for i in range(4):
                    day.arrive(3000 * i, "bad" if i == 3 else "good", files={f"docs/{i}": "x\n"} if i % 2 else None)
                self.check(day.play(4))
                world = day.world
                self.assertEqual(len([r for r in world.runs if r.event == "pull_request"]), 2)
                self.assertEqual(sum("sent this pull request back" in c for c in self.notes(world, 4)), 1)
                self.assertEqual(self.notes(world, 2), [])

    def test_a_job_that_was_renamed_on_the_branch_holds_up_nobody(self):
        """`test (18)` ran for #1 to #3. Then someone makes that `test (20)`."""
        day = self.day(dispatch(Job("test (18)"), Job("test (20)", later=True), required=()), context="workflow:CI")
        world, world.names = day.world, ()
        for i in range(3):
            day.arrive(i, ready=False)
            world.at(1800 + i, world.label, i + 1)
        world.at(1500, world.push_main, {".github/workflows/ci.yml": Workflow(jobs=(Job("test (20)"),)).text(called=True)})
        self.check(day.play(1))
        self.assertEqual(world.comments, [])

    def test_a_job_made_from_a_list_that_changed_holds_up_nobody_for_good(self):
        """CI makes its jobs from a list in another file. `test (18)` ran for #1 to #3, and is taken off that list
        before they fly. Then CI runs again for #1, and #2 is brought up to date."""
        day = self.day(dispatch(Job("test (18)"), Job("test (20)"), required=()), "--land", "squash", context="workflow:CI")
        world, plan = day.world, day.world.plan
        world.names = ()
        now = lambda tree: "test (20)" if holds(world, tree, "ci/list") else "test (18)"
        world.plan = lambda flow, tree: [job for job in plan(flow, tree) if job.lit or job.name.endswith(now(tree))]
        for i in range(3):
            day.arrive(i, ready=False)
            world.at(1800, world.label, i + 1)
        world.at(1500, world.push_main, {"ci/list": "20\n"})
        day.play(1.5, settle=0)
        self.assertEqual(self.open_pulls(world), [1, 2, 3])
        for n in 1, 2, 3:
            self.assertIn("If `main` has no such job any more, bring this pull request up to date with it.", self.notes(world, n)[0])
        world.test(world.pulls[1])
        world.push(2, update=True)
        day.play(1, settle=0)
        self.assertEqual((self.open_pulls(world), world.problems), ([3], []))
        self.assertIn("Took #1 back: its newest run has no `test (18)`.", self.said(day))

    def test_a_check_that_no_batch_runs_is_missed_whoever_changed_a_workflow_since(self):
        """The branch requires `e2e`, and lit starts CI alone. #1 and #2 are older than another workflow, or
        than that of `e2e` itself."""
        e2e = Workflow("E2E", "e2e.yml", (Job("e2e", 400),), on=("pull_request",))
        for later in False, True:
            with self.subTest(later=later):
                ci = Workflow(jobs=(Job("test", 300, blind=True),))
                day = self.day(calling(dict(ci=ci), *[e2e] * (not later), required=("test",)), context="workflow:CI")
                world, world.names = day.world, ("e2e",)

                def change():
                    if later:
                        world.workflows.append(e2e)
                    world.required = ("test", "e2e")
                    flow = e2e if later else Workflow("Stale", "stale.yml", (Job("stale"),), on=("schedule",))
                    world.push_main({f".github/workflows/{flow.file}": flow.text()})
                for i, word in enumerate(["good", "clash 1"]):
                    day.arrive(5 * i, ready=False)
                    world.at(1200 + i, world.push, i + 1, word)
                    world.at(1300 + i, world.label, i + 1)
                world.at(600, change)
                day.play(1.5, settle=0)
                self.assertEqual((world.problems, [landing for landing in world.landings if landing["ours"]]), ([], []))
                self.assertIn("`e2e` ran for it, but not in the test of batch", self.notes(world, 2)[0])

    def test_a_full_test_that_the_branch_loses_is_missed(self):
        """`full` ran for #1. Then someone makes it run in GitHub's queue only, and #2 fails it."""
        full = Job("full", 600)
        ci = Workflow(jobs=(Job("fast", 60, blind=True), full))
        day = self.day(calling(dict(ci=ci), required=("fast",)), "--direct-context", "job:full", context="job:fast")
        world, world.names = day.world, ("full",)
        world.open(ready=False)
        world.push_main({"notes": "x\n"})
        world.at(900, world.label, 1)

        def lose():
            for job in full, *(job for job in world.workflows[-1].jobs if job.name == "ci / full"):
                job.events = ("merge_group",)
            world.push_main({".github/workflows/ci.yml": ci.text(called=True)})
        world.at(3600, lose)
        world.at(4000, world.open, "bad")
        day.play(2.5, settle=0)
        self.assertEqual((world.problems, self.open_pulls(world)), ([], [2]))
        self.assertIn("passed without `full`, which had to be part of it", self.notes(world, 2)[0])

    def test_a_job_that_only_one_pull_request_has_holds_up_only_that_one(self):
        """`e2e` runs for pull requests that carry a label for it, such as #3."""
        e2e = Job("e2e", 300, events=("pull_request",), when=lambda world, tree: "3" in world.words(tree))
        day = self.day(dispatch(Job("test"), e2e, required=()), context="workflow:CI")
        world = day.world
        for i in range(6):
            day.arrive(240 * i)
        day.play(2, settle=0)
        self.assertEqual((world.problems, self.open_pulls(world)), ([], [3]))
        self.assertEqual([len(self.notes(world, n)) for n in range(1, 7)], [0, 0, 1, 0, 0, 0])
        self.assertIn("`e2e` ran for it, but not in the test of batch", self.notes(world, 3)[0])

    def test_a_check_of_somebody_else_that_never_ends_holds_up_nobody(self):
        """CI does not run for #1, which changes a document. A preview waits for someone's approval there."""
        document = lambda world, tree: holds(world, tree, "docs/1") and not holds(world, world.main, "docs/1")
        ci = Workflow(when=lambda world, tree: not document(world, tree))
        preview = Workflow("Preview", "preview.yml", (Job("preview", 10**7),), on=("pull_request",), when=document)
        day = self.day(calling(dict(ci=ci), preview, required=()), context="workflow:CI")
        world, heard = day.world, day.world.heard
        world.heard = lambda run: run.workflow is not preview and heard(run)
        day.arrive(0, files={"docs/1": "x\n"})
        for i in range(4):
            day.arrive(900 * i + 600)
        self.check(day.play(2))
        self.assertEqual(world.comments, [])

    def test_a_check_that_waits_for_a_runner_nobody_has_holds_up_only_its_own_pull_request(self):
        """CI on #3 asks for a runner that is switched off. Everything else gets one at once."""
        day = self.day(dispatch(required=()), "--land", "squash", context="workflow:CI")
        world, hand = day.world, day.world.hand

        def handing(runners=None):
            waits = [(run, ran) for run, ran in world.line if (run.event, run.branch) == ("pull_request", "topic-3")]
            world.line = [place for place in world.line if place not in waits]
            hand(runners)
            world.line += waits
        world.hand = handing
        for i in range(9):
            day.arrive(600 * i)
        day.play(5, settle=0)
        self.assertEqual((self.open_pulls(world), world.problems, len(world.comments)), ([3], [], 1))
        self.assertIn("`CI` has waited since", self.notes(world, 3)[0])
        waited = {n: (pr.merged - pr.ready) / 60 for n, pr in world.pulls.items() if n != 3}
        self.assertLess(max(waited.values()), 90, waited)

    def test_a_run_of_a_pull_request_that_never_gets_a_job_holds_up_nobody_else(self):
        """GitHub loses the run of CI on #3: it stays queued for good, without a job. The branch asks for nothing."""
        for land in "squash", "push":
            with self.subTest(land):
                day = self.day(dispatch(Job("test", 1200), required=()), "--land", land, context="workflow:CI")
                world, spread = day.world, day.world.spread

                def lose(run):
                    if run.branch == "topic-3" and run.event == "pull_request":
                        world.lost_runs.add(run.id)
                    spread(run)
                world.spread = lose
                for i in range(9):
                    day.arrive(300 * i)
                day.play(8, settle=0)
                self.assertEqual((self.open_pulls(world), world.problems, len(world.comments)), ([3], [], 1))
                self.assertIn("`CI` has waited since", self.notes(world, 3)[0])
                waited = {n: (pr.merged - pr.ready) / 60 for n, pr in world.pulls.items() if n != 3}
                self.assertLess(max(waited.values()), 90, waited)

    def test_a_test_that_never_ends_holds_up_nobody_else_for_long(self):
        """The test of #4 hangs, by itself and in every batch. That of the others takes half an hour."""
        day = self.day(dispatch(Job("test", 1800)), "--land", "squash")
        day.repair = lambda: None
        for i in range(12):
            day.arrive(600 * i, "hang" if i == 3 else "good")
        day.play(5, settle=0)
        world = day.world
        self.assertEqual((self.open_pulls(world), world.problems), ([4], []))
        self.assertIn("#4 makes room for the others: `test` takes far longer on it than usual.", self.said(day))
        waited = {n: (pr.merged - pr.ready) / 60 for n, pr in world.pulls.items() if n != 4}
        self.assertLess(max(waited.values()), 110, waited)

    def test_a_batch_that_failed_does_not_wait_for_a_check_that_nothing_works_on(self):
        """GitHub loses the run of CI on #4, and #6 fails together with #5."""
        day = self.day(dispatch(Job("test", 1200), required=()), "--land", "squash", context="workflow:CI")
        day.repair = lambda: None
        world, spread = day.world, day.world.spread

        def lose(run):
            if run.branch == "topic-4" and run.event == "pull_request":
                world.lost_runs.add(run.id)
            spread(run)
        world.spread = lose
        for i in range(8):
            day.arrive(i, "clash 5" if i == 5 else "good")
        day.play(8, settle=0)
        self.assertEqual((self.open_pulls(world), world.problems), ([4, 6], []))
        waited = {n: (pr.merged - pr.ready) / 60 for n, pr in world.pulls.items() if n not in (4, 6)}
        self.assertLess(max(waited.values()), 150, waited)

    def test_a_test_that_waits_for_a_runner_says_nothing_about_anybody(self):
        """No runner is free from 0:30 to 6:00."""
        day = self.day(dispatch(required=()), context="workflow:CI")
        world = day.world
        world.at(1800, world.hand, 0)
        world.at(6 * 3600, world.hand, 20)
        for i in range(6):
            day.arrive(i, ready=False)
            world.at(60 if i < 2 else 1810 + i, world.label, i + 1)
        self.check(day.play(7))
        self.assertEqual(world.comments, [])
        self.assertTrue(any(code and "minutes for a runner" in out for _, code, out in day.log))

    def test_a_run_that_never_gets_a_job_is_replaced(self):
        """GitHub loses the first run for a batch after an hour: it stays queued for good."""
        for kind in pull, dispatch:
            with self.subTest(kind.__name__):
                day = self.day(kind(), context="workflow:CI")
                world, spread = day.world, day.world.spread

                def lose(run):
                    batch = run.branch.startswith(("lit/flight/", "codex/ci/"))
                    if world.now > START + 3600 and batch and not world.lost_runs:
                        world.lost_runs.add(run.id)
                    spread(run)
                world.spread = lose
                for i in 0, 1, 4000, 4001, 4002:
                    day.arrive(i)
                self.check(day.play(5, settle=0))
                self.assertEqual((len(world.lost_runs), world.comments), (1, []))
                self.assertIn("no job for", self.said(day))
                # Nothing else happens, so lit looks when its clock strikes.
                waited = [pr.merged - pr.ready for pr in world.pulls.values() if not pr.batch]
                self.assertLess(max(waited), 4500)
                self.assertFalse(any(code for _, code, _ in day.log))

    def test_a_run_that_waits_for_its_turn_is_waited_for(self):
        """CI runs once at a time, and a run that waits shows no job. A second workflow has a job `test` that only
        says something, as GitHub's documentation has it for a filter of paths. #1 and #2 change a document each,
        pass both, and do not work together. Or #2 is bad, and waits for that of #1 when lit first sees it."""
        for kind, bad in (pull, False), (dispatch, True), (pull, True):
            with self.subTest(kind.__name__, bad=bad):
                either = lambda world, tree: True
                ci = Workflow(on=("pull_request",), when=either, alone=True)
                skip = Workflow("CI", "ci-skip.yml", (Job("test", 5, idles=True),), on=("pull_request",), when=either)
                setting = pulling(ci, skip) if kind is pull else calling(dict(ci=ci), skip)
                day = self.day(setting, "--land", "squash", fix_after=10**6)
                world = day.world
                for i, word in enumerate(["good", "bad" if bad else "clash 1"]):
                    files = {f"docs/{i + 1}": "x\n"}
                    day.arrive(i, word, files=files, ready=bad and i == 1)
                    if not bad:
                        world.at(1500 + i, world.label, i + 1)
                if not bad:  # another run is on its way when the batch takes off
                    world.at(1490, lambda: world.test(world.pulls[world.open(ready=False)]))
                day.play(2, settle=0)
                self.assertEqual(world.problems, [])
                self.assertEqual(world.pulls[2].state, "OPEN")

    def test_an_app_that_reports_once_ci_is_over_is_waited_for(self):
        """The branch requires `coverage`, which an App reports on a pull request after its CI. That takes an
        hour."""
        app = Workflow("Coverage", "", (Job("coverage", 20, blind=True),), on=("late",), app=254)
        ci = Workflow(jobs=(Job("test", 3600),))
        for context in "workflow:CI", "job:test":
            with self.subTest(context):
                setting = calling(dict(flight=ci), app, required=("test", "coverage"))
                day = self.day(setting, "--land", "squash", context=context, every=900)
                world, spread, told = day.world, day.world.spread, set()

                def then(run):
                    spread(run)
                    if run.done and run.event == "pull_request" and run.workflow is ci and run.id not in told:
                        told.add(run.id)
                        world.start("late", run.sha, run.branch, workflows=[app])
                        world.at(60, world.wake, "a status")
                world.spread = then
                world.names = ("test",)
                for i in range(4):
                    day.arrive(600 * i)
                self.check(day.play(4))
                self.assertEqual(world.comments, [])

    def test_checks_that_never_start_are_called_out(self):
        settings, chosen = pull()
        out = self.stuck(self.day((dict(settings, app=False), chosen)))
        self.assertIn("Checks do not start for a pull request opened with a workflow's own GITHUB_TOKEN", out)

    def test_two_workflows_of_one_name_both_count(self):
        """The one that starts last is over long before the other fails."""
        slow = Job("slow", 300, breaks=lambda world, tree: ["good"] != world.words(tree).get("1", ["good"]))
        more, quick = Workflow(file="more.yml", jobs=(slow,)), Workflow(jobs=(Job("quick", 60),))
        day = self.day(calling(dict(more=more, flight=quick), required=()), context="workflow:CI")
        day.world.names = ("quick", "slow")
        day.arrive(0, "good but slow finds out")
        self.check(day.play(1))

    def test_a_job_of_lits_own_workflow_can_have_the_name_of_a_required_check(self):
        """GitHub shows the run that a label starts on the pull request: there that job is skipped, and
        the run fails while the branch is broken."""
        ci = Workflow(jobs=(Job("build"), Job("test", needs=("build",), collects=True)))
        day = self.day(calling(dict(test=ci)))
        world, world.names = day.world, ("build",)
        for i in range(3):
            day.arrive(60 * i, ready=False)
            world.at(3600 + 1800 * i, world.label, i + 1)
        world.at(1800, world.push_main, {"changes/0": "bad\n"})
        world.at(3 * 3600, world.push_main, {"changes/0": "good\n"})
        self.check(day.play(3, settle=4))

    def test_a_check_under_a_wrong_name_is_explained_on_the_pull_request(self):
        day = self.day(dispatch(), context="test")  # a commit status, which an Actions job is not
        day.arrive(0)
        day.play(2, settle=0)
        self.assertEqual(day.world.landings, [])
        [note] = self.notes(day.world, 1)
        self.assertIn("call it `job:test`", note)
        for shown in "CI / test", "CI / test (pull_request)":  # as GitHub's page has it
            with self.subTest(shown):
                day = self.day(dispatch(), context=shown)
                day.arrive(0)
                day.play(2, settle=0)
                [note] = self.notes(day.world, 1)
                self.assertIn("call it `job:test`, or `workflow:CI` for all of that workflow", note)
        app = Workflow("App", "", (Job("circle"),), on=("pull_request",), app=8329)
        settings, chosen = pull(required=())
        for context in "circle", "job:circle":
            with self.subTest(context):
                day = self.day((dict(settings, workflows=(app,)), chosen), context=context)
                day.arrive(0)
                day.play(2, settle=0)
                self.assertIn("call it `check:circle`", self.notes(day.world, 1)[-1])

    def test_every_check_that_the_branch_requires_counts_for_a_batch(self):
        """`lint` is in the branch's rules only. It fails where changes/3 meets changes/2."""
        day = self.day(dispatch(Job("test"), Job("lint", 60, breaks=met), required=("test", "lint")))
        world, world.names = day.world, ("test", "lint")
        for i in range(4):
            day.arrive(30 * i, "good 2" if i == 2 else "good")
        self.check(day.play(2))
        [note] = self.notes(world, 3)
        self.assertIn("Failed check: `flight / lint`", note)

    def test_a_check_that_another_app_must_report(self):
        """`preview` is another App's check. A job of that name says nothing about it, and only a batch
        that is a pull request gets one."""
        for kind in pull, dispatch:
            with self.subTest(kind.__name__):
                settings, chosen = kind(Job("test"), Job("preview", 5), required=("test", "preview"))
                app = Job("preview", 900, breaks=lambda world, tree: ["good", "ugly"] in world.words(tree).values())
                settings["workflows"] += (Workflow("App", "", (app,), on=("pull_request",), app=8329),)
                day = self.day((settings, chosen))
                for i in range(4):
                    day.arrive(30 * i, "good ugly" if i == 1 else "good")
                self.check(day.play(2))
                world = day.world
                self.assertEqual([len(pr.comments) for pr in world.pulls.values() if not pr.batch], [0] * 4)
                order = [n for landing in world.landings for n in landing["pulls"]]
                self.assertEqual(order[-1], 2)

    def test_another_ci_that_builds_the_branches_of_batches_is_heard(self):
        """It reports `full`, which #2 fails where #1 is in. No workflow of the repository has that."""
        app = Workflow("App", "", (Job("full", 400, breaks=met),), on=("push",), branches=None, app=8329)
        ask = "--direct-context", "check:full"
        for more, required in (ask, ("test",)), (("--context", "check:full"), ()), ((), ("test", "full")):
            with self.subTest(more, required=required):
                day = self.day(calling(dict(ci=Workflow()), app, required=required), *more, "--land", "squash", every=600)
                world, world.names = day.world, ("test", "full")
                for i, word in enumerate(["good", "good 1", "good"]):
                    day.arrive(30 * i, word)
                self.check(day.play(3))
                self.assertIn("Failed check: `full`", self.notes(world, 2)[0])
                self.assertEqual(self.notes(world, 1) + self.notes(world, 3), [])
        # It builds nothing but what people push.
        day = self.day(calling(dict(ci=Workflow()), app), *ask, every=600)
        day.world.elsewhere = lambda: None
        day.arrive(0)
        day.arrive(30)
        day.play(2, settle=0)
        self.assertEqual((day.world.landings, day.world.problems), ([], []))
        self.assertIn("passed without `full`, which had to be part of it", self.notes(day.world, 1)[0])
        self.assertIn("with #1, #2: waiting for someone else to report `full`.", self.said(day))

    def test_a_status_that_a_job_posts_about_a_batch_counts(self):
        """The job ends well either way, and its status says how the test went. #2 breaks it where #1 is in."""
        for kind in pull, dispatch:
            with self.subTest(kind.__name__):
                day = self.day(kind(Job("report", 300, blind=True, status="suite"), required=("suite",)), context="suite")
                world, world.names, post = day.world, ("report",), day.world.post
                world.post = lambda run, ran, state: post(run, ran, state if state != "SUCCESS" else world.verdict(run.tree))
                for i, word in enumerate(["good", "clash 1", "good"]):
                    day.arrive(5 * i, word)
                self.check(day.play(2))
                self.assertIn("Failed check: `suite`", self.notes(world, 2)[0])
                self.assertEqual(self.notes(world, 1) + self.notes(world, 3), [])

    def test_a_job_that_may_fail_holds_up_nobody(self):
        """`next` is allowed to fail. It does so for everybody, or for #2 alone; or the file has a condition
        that lit cannot work out."""
        for kind in pull, dispatch:
            for may, breaks in (True, None), (True, "lib/2"), ("matrix.new", None), ("matrix.new", "lib/2"):
                with self.subTest(kind.__name__, may=may, breaks=breaks):
                    fails = lambda world, tree, breaks=breaks: not breaks or holds(world, tree, breaks)
                    day = self.day(kind(Job("test"), Job("next", 300, breaks=fails, may_fail=may)), context="workflow:CI")
                    for i in range(3):
                        day.arrive(60 * i, files={f"lib/{i + 1}": "x\n"})
                    day.repair = lambda: None
                    self.check(day.play(2))
                    self.assertEqual(day.world.comments, [])

    def test_a_required_job_may_not_fail_whatever_its_workflow_says(self):
        """`e2e` has `continue-on-error: true`, so its run passes without it. GitHub shows it as failed, and merges
        nothing with that. It fails with #1 and #2 together."""
        for kind, context, required, *more in [
            (pull, "workflow:CI", ("test", "e2e")),
            (dispatch, "workflow:CI", ("test", "e2e")),
            (dispatch, "job:test", ("test",), "--direct-context", "job:e2e"),
        ]:
            with self.subTest(kind.__name__, context=context):
                jobs = Job("test", 300), Job("e2e", 600, may_fail=True, breaks=met)
                day = self.day(kind(*jobs, required=required), "--land", "squash", *more, context=context, fix_after=10**6)
                world, world.names = day.world, ("test", "e2e")
                day.arrive(0)
                day.arrive(1, "good 1")
                day.arrive(4000)
                day.play(3, settle=0)
                self.assertEqual((world.problems, self.open_pulls(world)), ([], [2]))
                self.assertIn("sent this pull request back", self.notes(world, 2)[0])

    def test_a_failure_of_a_test_that_no_job_shows_ends_nothing_too_early(self):
        """lit runs in the test itself, and nobody told it what became of the jobs that its own needs."""
        day = self.day(dispatch(Job("test"), Job("next", 300, may_fail="matrix.new", breaks=met)), context="workflow:CI")
        day.world.tells = False
        for i, word in enumerate(["good", "good 1", "bad", "good"]):
            day.arrive(60 * i, word)
        self.check(day.play(3))
        self.assertEqual([len(self.notes(day.world, n)) for n in range(1, 5)], [0, 0, 0, 0])

    def test_a_status_and_a_job_of_one_name(self):
        for context in "test", "job:test":
            with self.subTest(context):
                self.busy_day(self.day(dispatch(Job("test", status="test")), context=context), 12, count=4)

    def test_a_check_by_whoever_reports_it_needs_lits_own_queue(self):
        world = self.day(pull()).world
        for option, more in ("--context", ()), ("--direct-context", ("--context", "job:x")):
            code, out = world.lit(*more, option, "check:x", "tick")
            self.assertEqual(code, 2, out)
            self.assertIn(f"argument {option}: check:x needs --queue lit", out)

    def test_an_app_that_is_down_for_an_hour_keeps_nobody_out_for_good(self):
        """The branch requires `preview`, a check of another App, which says nothing about the batch of #4 and #5."""
        app = Workflow("App", "", (Job("preview", 60),), on=("pull_request",), app=8329, when=lambda world, tree: not down)
        down, ci = [], Workflow()
        day = self.day(pulling(ci, app, required=("test", "preview")))
        world = day.world
        for i in 0, 1, 2400, 2460, 2520:
            day.arrive(i, ready=i < 60)
        world.at(3700, down.append, "it")
        for n in 3, 4, 5:
            world.at(3720, world.label, n)
        world.at(7200, down.clear)
        day.play(5, settle=0)
        self.assertEqual((self.open_pulls(world), world.problems), ([4, 5], []))
        self.assertIn("passed without `preview`", self.notes(world, 4)[0])
        self.assertIn("whoever reports it has to do so for the pull request that lit opens for a batch, too", self.notes(world, 5)[0])
        self.assertIn("with #4, #5: waiting for someone else to report `preview`.", self.said(day))
        self.check(day.play(6, settle=0))

    def test_a_test_that_another_app_reports(self):
        """Nothing runs on Actions but lit. `check:` names a check whoever reports it."""
        app = Workflow("App", "", (Job("circle", 600),), on=("pull_request",), app=8329)
        settings, chosen = pull(required=())
        day = self.day((dict(settings, workflows=(app,)), chosen), context="check:circle", every=600)
        day.world.names = ("circle",)
        self.busy_day(day, 16, count=5)

    # The branch

    def test_workflows_that_follow_a_landing_are_started(self):
        settings, chosen = dispatch()
        deploy = Workflow("Deploy", "deploy.yml", (Job("deploy", 60),), on=("push", "workflow_dispatch"))
        settings["workflows"] += (deploy,)
        for land in "push", "squash":
            with self.subTest(land):
                day = self.day((settings, chosen), "--after", "deploy.yml", "--land", land)
                self.busy_day(day, 13, count=5)
                deployed = [run.sha for run in day.world.runs if run.workflow is deploy]
                self.assertEqual(deployed[-1], day.world.main)
                self.assertLessEqual(len(deployed), len(day.world.landings))

    def test_rules_that_lit_cannot_land_under_are_named_before_anything_is_tested(self):
        for said, rules, *options in [
            ("asks for a merge queue, so GitHub merges nothing outside its own", dict(rules=("merge_queue",)), "--land", "squash"),
            ("asks for a merge queue, so GitHub merges nothing outside its own", dict(classic=True, queue=True), "--land", "squash"),
            ("Name the check of the full test with --direct-context", dict(classic=True, queue=True)),
            ("asks for branches to be up to date before merging", dict(strict=True), "--land", "merge"),
            ("asks for a linear history", dict(rules=("required_linear_history",)), "--land", "merge"),
            ("asks for a linear history, and a batch that lit pushes has merge commits", dict(rules=("required_linear_history",))),
            ("Only some may update main, so GitHub calls every pull request there blocked, and lit cannot tell which"
             " ones the rule `code_scanning` holds back.", dict(rules=("update", "code_scanning"))),
            ("the rule `required_signatures` holds back", dict(rules=("update", "required_signatures"))),
            ("the rule `commit_message_pattern` holds back", dict(rules=("update", "commit_message_pattern"))),
            ("its classic branch protection holds back", dict(rules=("update",), classic=True)),
        ]:
            with self.subTest(said):
                day = self.day(dispatch(**rules), *options)
                self.assertIn(said, self.stuck(day))
                self.assertEqual([r for r in day.world.runs if r.event == "workflow_dispatch"], [])

    def test_nobody_goes_back_for_what_the_branch_breaks_by_itself(self):
        """Someone breaks the branch while eight wait, and #9 repairs it hours later. Until then lit looks
        once an hour whether it is any better, and tries nobody again."""
        day = self.day(dispatch(required=()), context="workflow:CI")
        world = day.world
        for i in range(8):
            day.arrive(i, ready=False)
            world.at(1000 + i, world.label, i + 1)
        world.at(900, world.push_main, {"changes/0": "bad\n"})
        world.at(4 * 3600, lambda: world.open(files={"changes/0": "good\n"}))
        day.play(3.9, settle=0)
        tested = [run for run in world.runs if run.event == "workflow_dispatch"]
        self.assertLessEqual(len(tested), 8)
        self.assertTrue(day.log[-1][1] and "by itself does not pass its test" in day.log[-1][2], day.log[-1])
        self.check(day.play(1))
        self.assertLess(world.pulls[9].merged - world.pulls[9].ready, 1500)
        self.assertEqual([c for c in world.comments if "sent this pull request back" in c], [])

    def test_the_repair_of_a_broken_branch_can_be_among_those_that_wait_for_it(self):
        """Someone breaks the branch. #3 repairs it, but flies with #1 and #2, which do not work together. lit
        tells them all what they wait for. Its author takes the label off, and puts it on again."""
        for seconds in 10, 900:
            with self.subTest(seconds):
                day = self.day(dispatch(), "--land", "squash")
                world = day.world
                for word in "good", "clash 1":
                    world.open(word, ready=False)
                world.at(800, world.push_main, {"changes/0": "bad\n"})
                world.at(860, lambda: world.open(files={"changes/0": "good\n"}, ready=False))
                world.at(900, world.push_main, {"notes": "x\n"})
                for n in 1, 2, 3:
                    world.at(1700, world.label, n)
                told = lambda: all("does not pass its test by itself" in "".join(self.notes(world, n)) for n in (1, 2, 3))
                day.play(4, settle=0, until=told)
                self.assertEqual((told(), self.open_pulls(world), world.problems), (True, [1, 2, 3], []))
                again = world.now
                world.label(3, off=True)
                world.at(seconds, world.label, 3)
                self.check(day.play(3))
                self.assertLess(world.pulls[3].merged - again, seconds + 900)
                self.assertEqual({self.notes(world, n)[-1] for n in (1, 3)}, {f"{DONE}: it has landed.\n"})

    def test_a_test_of_the_branch_that_never_started_proves_nothing(self):
        """The branch is broken, and the first start of its own test gets lost."""
        day = self.day(dispatch(), fix_after=10**7)
        world, actions, lost = day.world, day.world.actions, []

        def losing(method, parts, asked, body):
            if parts[-1] == "dispatches" and not lost:
                sha = world.refs(f"refs/heads/{body['ref']}")[f"refs/heads/{body['ref']}"]
                if world.tree(sha) == world.tree(world.main):
                    lost.append(sha)
                    return 204, None
            return actions(method, parts, asked, body)
        world.actions = losing
        day.arrive(0, ready=False)
        world.at(900, world.push_main, {"changes/0": "bad\n"})
        world.at(1000, world.label, 1)
        day.play(3, settle=0)
        self.assertTrue(lost)
        self.assertNotIn("Nothing is wrong", self.said(day))
        [note] = self.notes(world, 1)
        self.assertIn("`main` does not pass its test by itself, so nothing can land on it", note)
        self.assertIn("by itself does not pass its test", day.log[-1][2])

    def test_pushes_that_outrun_ci_are_called_out(self):
        """Someone pushes every 8 minutes for an hour and a half, and CI takes 10."""
        day = self.day(dispatch(), every=600)
        world = day.world
        for i in range(3):
            day.arrive(60 * i)
        for i in range(11):
            world.at(480 * (i + 1), world.push_main, {f"notes/{i}": "x\n"})
        self.check(day.play(1.5))
        self.assertTrue(any(code and "main was pushed to 3 times in a row" in out for _, code, out in day.log))
        self.assertEqual(day.log[-1][1], 0)

    def test_pushes_by_others_are_built_upon(self):
        day = self.day(pull())
        for i in range(5):
            day.arrive(500 * i)
            day.world.at(700 * i + 300, day.world.push_main, {f"notes/{i}": "x\n"})
        self.check(day.play(1))

    def test_a_branch_that_refuses_the_landing_says_why_and_nothing_is_tested_again(self):
        day = self.day(dispatch())
        world, refusal = day.world, day.world.remote / "refuse-main"
        refusal.write_text("GH013: Repository rule violations found for refs/heads/main.\n")
        self.assertIn("GH013: Repository rule violations found", self.stuck(day, pushed=False))
        tested = len(world.runs)
        refusal.unlink()
        self.check(day.play(1))
        self.assertEqual(len([r for r in world.runs[tested:] if r.event == "workflow_dispatch"]), 0)

    def test_a_branch_called_lit_is_in_the_way_of_the_records(self):
        day = self.day(dispatch())
        day.world.git("update-ref", "refs/heads/lit", day.world.main)
        self.assertIn("This repository has a branch called `lit`.", self.stuck(day))
        day.world.git("update-ref", "-d", "refs/heads/lit")
        self.check(day.play(1))

    def test_a_frozen_branch_keeps_what_has_passed(self):
        """For a release someone lets nobody update the branch from 1:00 to 7:00."""
        day = self.day(dispatch(), "--land", "squash")
        world, old = day.world, day.world.main
        day.arrive(0)
        world.at(3600, world.rules.append, "update")
        for i in range(4):
            world.at(3700 + 120 * i, lambda: world.open(onto=old))

        def thaw():
            world.rules.clear()
            world.wake("someone runs lit")
        world.at(7 * 3600, thaw)
        day.play(6.9, settle=0)
        self.assertIn("takes no merges now", day.log[-1][2])
        tested = len([run for run in world.runs if run.event == "workflow_dispatch"])
        self.assertLess(tested, 5)
        self.check(day.play(1, settle=0))

    def test_branches_that_may_not_be_deleted_are_left_for_later(self):
        """A rule for all branches keeps lit from deleting any before 4:00."""
        day = self.day(dispatch(), "--land", "squash")
        world, rest, asked = day.world, day.world.rest, []

        def counted(method, url, body):
            if method == "DELETE" and "/git/refs/" in url.path:
                asked.append(world.now)
            return rest(method, url, body)
        world.rest, world.keeps = counted, True
        for i in range(12):
            day.arrive(3000 * (i // 3) + i % 3)
        world.at(4 * 3600, setattr, world, "keeps", False)
        day.play(3.9, settle=0)
        self.assertLess(len(asked), 6)
        self.assertIn("lit tries again in an hour", self.said(day))
        self.check(day.play(1.5))

    def test_a_private_repository_without_branch_rules(self):
        self.busy_day(self.day(dispatch(rules=None, protected=False)), 10, count=5)

    # Pull requests

    def test_pull_requests_that_change_in_the_air_do_not_land_as_they_were(self):
        for kind in pull, dispatch:
            with self.subTest(kind.__name__):
                day = self.day(kind())
                world = day.world
                world.git("update-ref", "refs/heads/other", world.main)
                for _ in range(8):
                    world.open()
                pulls = world.pulls
                old = pulls[1].head

                def change():
                    self.assertTrue(world.record("train").get("flights"))
                    world.push(1)
                    world.label(2, off=True)
                    pulls[3].draft = True
                    pulls[4].approved = False
                    pulls[5].base, pulls[5].retargeted = "other", True
                    pulls[6].state = "CLOSED"
                    pulls[7].threads.append("why?")
                world.at(500, change)
                day.play(2, settle=0)
                self.assertEqual(world.problems, [])
                self.assertEqual([n for n, pr in pulls.items() if pr.state == "MERGED" and not pr.batch], [1, 8])
                self.assertNotEqual(pulls[1].head, old)
                self.assertIn("review threads", "".join(self.notes(world, 7)))

    def test_a_conflict_is_told_in_a_comment(self):
        day = self.day(dispatch(), fix_after=3600)
        for i in range(2):
            day.arrive(i, files={"shared.txt": f"{i}\n"})
        self.check(day.play(2))
        self.assertEqual(self.notes(day.world, 2), [f"{DONE}: it has landed.\n"])
        said = self.said(day)
        self.assertIn("Hold #2: it cannot be merged on top of what is ahead of it.", said)
        self.assertIn("Hold #2: it conflicts with main. Merge main into it, or rebase it.", said)

    def test_a_comment_stays_true_when_the_next_try_fails_its_own_check(self):
        """#2 conflicts with #1. Its next commit does not, but has a bug, and another day goes by."""
        day = self.day(dispatch(), fix_after=1e9)
        world = day.world
        for i in range(2):
            day.arrive(i, files={"shared.txt": f"{i}\n"})
        day.play(1, settle=0)
        self.assertIn("it conflicts with main", self.notes(world, 2)[-1])
        world.move_head(world.pulls[2], world.commit(world.main, {"changes/2": "bad\n"}, "no conflict, but a bug"))
        day.play(1, settle=0)
        [note] = self.notes(world, 2)
        self.assertIn("lit does not land this pull request yet: `job:test` failed on it.", note)
        world.push(2, "good", update=True)
        day.play(0.1, settle=0)
        self.assertEqual(self.notes(world, 2), ["lit has this pull request in line again.\n"])
        self.check(day.play(1))
        self.assertEqual(self.notes(world, 2), [f"{DONE}: it has landed.\n"])

    def test_a_comment_says_so_when_lit_has_nothing_to_do_with_it_any_more(self):
        """Four wait for an answer in a review. One is closed, one loses its label, one goes into another
        branch, and one gets its answer."""
        day = self.day(dispatch())
        world, pulls = day.world, day.world.pulls
        world.git("update-ref", "refs/heads/other", world.main)
        for i in range(4):
            day.arrive(i, threads=["why?"])
        day.play(1, settle=0)
        self.assertEqual({note.partition(".")[0] for note in world.comments}, {f"{HELD}: it has unresolved review threads"})
        pulls[1].state, pulls[3].base = "CLOSED", "other"
        world.label(2, off=True)
        pulls[4].threads.clear()
        day.play(1.1, settle=0)
        ends = "it was closed", "its `lit-ready` label was taken off", "it is not for main any more", "it has landed"
        self.assertEqual([self.notes(world, n) for n in pulls], [[f"{DONE}: {end}.\n"] for end in ends])

    def test_a_conflict_is_told_even_if_github_has_yet_to_work_it_out(self):
        """GitHub runs no CI for a pull request in conflict, so nothing wakes lit again, which looks twice a day
        by itself."""
        for unknown in range(4):
            with self.subTest(unknown):
                day = self.day(dispatch(unknown=unknown), "--land", "squash", every=12 * 3600, fix_after=10**7)
                world, old = day.world, day.world.main
                world.push_main({"shared.txt": "another\n"})
                world.at(300, lambda: world.open(files={"shared.txt": "mine\n"}, onto=old))
                day.play(1, settle=0)
                [note] = self.notes(world, 1)
                self.assertIn(f"{HELD}: it conflicts with main. Merge main into it, or rebase it.", note)

    def test_a_stack_that_github_cannot_squash_holds_up_nobody(self):
        """#2 is built on #1 and changes the same line again. Once #1 is squashed, that is a conflict, although
        git merges both into main without one."""
        day = self.day(dispatch(), "--land", "squash", fix_after=3600)
        world = day.world
        lines = [f"one\ntwo, {what}\nthree\n" for what in ("first", "second")]
        world.open(files={"shared.txt": lines[0]}, ready=False)
        world.open(files={"shared.txt": lines[1]}, onto=world.pulls[1].head, ready=False)
        world.at(700, world.push_main, {"notes": "x\n"})
        for n in 1, 2:
            world.at(720 + n, world.label, n)
        day.arrive(60)
        day.arrive(120)
        self.check(day.play(3))
        for n in 1, 3, 4:
            self.assertLess(world.pulls[n].merged - START, 1500, n)
        self.assertIn("Hold #2: GitHub cannot merge it right after what is ahead of it.", self.said(day))
        self.assertEqual(self.notes(world, 2), [f"{DONE}: it has landed.\n"])

    def test_a_pull_request_that_went_back_flies_again_once_its_label_is_off(self):
        """What #2 needs is out of order for two hours."""
        down = lambda world, tree: 300 <= world.now - 1_700_000_000 < 7200 and "2" in world.words(tree)
        day = self.day(dispatch(Job("test", breaks=down)), fix_after=10**7)
        world = day.world
        day.arrive(0)
        day.arrive(10)
        world.at(625, world.push_main, {"notes": "x\n"})
        world.at(3 * 3600, lambda: world.label(2, "lit-returned", off=True))
        day.play(2, settle=0)
        self.assertEqual((self.open_pulls(world), "lit-returned" in world.pulls[2].labels), ([2], True))
        self.check(day.play(2))

    def test_a_pull_request_that_went_back_flies_again_at_once(self):
        """What #1 needs is out of order when it flies, and works again when lit sends it back. A minute later
        its author takes the label off. lit looks twice a day by itself."""
        down = []
        broken = lambda world, tree: down and holds(world, tree, "changes/1")
        day = self.day(dispatch(Job("test", breaks=broken)), every=12 * 3600, fix_after=10**7)
        world, mark = day.world, day.world.mark

        def marking(pr, name, off=False):
            mark(pr, name, off)
            if name == "lit-returned" and not off:
                down.clear()
                world.at(60, lambda: world.label(1, name, off=True))
        world.mark = marking
        world.open(ready=False)
        world.at(700, down.append, "a server")
        world.at(700, world.push_main, {"notes": "x\n"})
        world.at(720, world.label, 1)
        self.check(day.play(3, settle=0))
        self.assertIn("sent this pull request back", self.notes(world, 1)[0])
        off = next(at for on, name, at in world.pulls[1].history if name == "lit-returned" and not on)
        self.assertLess(world.pulls[1].merged - off, 900)

    def test_a_push_in_the_last_second_is_not_landed_over(self):
        for kind, land in (pull, "push"), (dispatch, "squash"):
            with self.subTest(land):
                day = self.day(kind(), "--land", land)
                world, pushed = day.world, []

                def push(method, raw, query):
                    # lit just read the pull requests, and what it reads next is the branch.
                    flights = world.record("train").get("flights")
                    if not pushed and flights and "mergeStateStatus" in query and world.verdict and any(
                            (world.tree(flights[0]["tip"]), "test") in world.green for _ in [0]):
                        pushed.append(world.push(1))
                world.after = push
                world.open()
                world.open()
                self.check(day.play(1))
                self.assertEqual(world.pulls[1].head, pushed[0])

    def test_a_pull_request_that_keeps_changing_holds_up_the_others_only_twice(self):
        day = self.day(dispatch())
        world = day.world

        def again():
            if world.now < 1_700_000_000 + 7200:
                world.push(1, "good")
                world.at(420, again)
        day.arrive(0)
        world.at(420, again)
        for i in range(12):
            day.arrive(60 + 600 * i)
        self.check(day.play(2))
        self.assertEqual(sum("#1 leaves batch" in out for _, _, out in day.log), 2)
        slowest = max(pr.merged - pr.ready for n, pr in world.pulls.items() if n != 1 and not pr.batch)
        self.assertLess(slowest, 40 * 60)

    def test_a_workflow_change_that_the_token_may_not_push_does_not_stop_the_others(self):
        day = self.day(dispatch())
        world = day.world
        (world.remote / "no-workflows").touch()
        world.open()
        world.open(files={".github/workflows/ci.yml": world.workflows[0].text(called=True) + "# faster\n"})
        world.open()
        day.play(1, settle=0)
        self.assertEqual((world.problems, self.open_pulls(world)), ([], [2]))
        self.assertIn("it changes a workflow file", "".join(self.notes(world, 2)))

    def test_a_workflow_change_that_is_tested_as_it_is_waits_for_a_person(self):
        """#1 holds the tip of the branch, so lit pushes no batch for it. That its token may not change a
        workflow turns out when it lands."""
        for land in "push", "squash":
            with self.subTest(land):
                day = self.day(dispatch(), "--land", land)
                world = day.world
                (world.remote / "no-workflows").touch()
                world.open(files={".github/workflows/ci.yml": world.workflows[0].text(called=True) + "# faster\n"})
                for i in range(3):
                    day.arrive(1500 + 600 * i)
                day.play(3, settle=0)
                self.assertEqual((world.problems, self.open_pulls(world)), ([], [1]))
                self.assertIn("it changes a workflow file", "".join(self.notes(world, 1)))

    def test_github_is_asked_about_fewer_at_once_when_it_takes_too_long(self):
        """It gives up on a question about more than seven pull requests, after ten seconds or at once."""
        much = dict(data=dict(repository={}), errors=[dict(type="RESOURCE_LIMITS_EXCEEDED", message="Resource limits for this query exceeded.")])
        for refusal in (502, dict(message="Bad Gateway")), (200, much):
            with self.subTest(refusal[0]):
                day = self.day(dispatch())
                world, reply, asked = day.world, day.world.reply, []

                def replying(method, raw, body):
                    many = (body or {}).get("query", "").count(":pullRequest(number:")
                    if many:
                        asked.append((world.now, many))
                    return refusal if many > 7 else reply(method, raw, body)
                world.reply = replying
                for i in range(12):
                    day.arrive(20 * i)
                self.check(day.play(1))
                self.assertEqual((day.failed, world.comments), (0, []))
                self.assertGreater(max(many for _, many in asked), 7)
                given_up = [at for at, many in asked if many > 7]
                self.assertEqual(len(given_up), len(set(given_up)))  # once in a pass

    def test_a_pull_request_that_github_no_longer_shows_holds_up_nobody(self):
        """It suspends the account that opened #2 while a batch has that, #3 while a comment says what keeps
        it out, and #4 just before it goes back."""
        for app in False, True:
            with self.subTest(app=app):
                day = self.day(pull() if app else dispatch())
                world, late = day.world, 9000

                def vanish(*numbers):
                    world.gone |= set(numbers)
                day.arrive(0)
                for i in range(2):
                    day.arrive(3600 + 10 * i)
                day.arrive(3620, "bad")
                world.at(3500, world.push_main, {"shared.txt": "one\nTWO\nthree\n"})
                world.at(3630, lambda: world.open(files={"shared.txt": "one\n2\nthree\n"}, onto=world.git("rev-parse", "main~1")))
                day.fix_after = 10**6
                world.at(3900, vanish, 2)
                world.at(late - 100, vanish, 4, 5)
                for i in range(4):
                    day.arrive(late + 300 * i)
                day.play(5, settle=0)
                self.assertEqual((world.problems, day.failed), ([], 0))
                self.assertEqual(self.open_pulls(world), [2, 4, 5])
                self.assertNotIn("Could not", day.log[-1][2])

    def test_the_first_pass_creates_the_label(self):
        day = self.day(dispatch())
        said = [day.world.lit(*day.options, "tick") for _ in range(2)]
        self.assertEqual([code for code, _ in said], [0, 0], said)
        self.assertEqual(day.world.known_labels, {"lit-ready"})
        self.assertEqual(["Created the label `lit-ready`." in out for _, out in said], [True, False])

    def test_forks_and_twins(self):
        """A fork's branch cannot be landed; two pull requests on one commit land once each."""
        day = self.day(dispatch())
        world = day.world
        world.open(fork=True)
        world.open()
        twin = world.pulls[2]
        world.pulls[3] = type(twin)(3, "topic-3", twin.head, opened=world.now)
        world.git("update-ref", "refs/heads/topic-3", twin.head)
        world.label(3)
        day.play(1, settle=0)
        self.assertEqual((world.problems, self.open_pulls(world)), ([], [1]))
        self.assertIn("another repository", "".join(self.notes(world, 1)))

    def test_what_keeps_a_pull_request_out_of_line_is_named(self):
        """GitHub's page says itself that a pull request is a draft or needs an approval."""
        day = self.day(dispatch())
        world = day.world
        world.open(draft=True)
        world.open(approved=False)
        world.open(branch="lit/faster")
        world.git("update-ref", "refs/heads/lit/flight/main/faster", world.main)
        day.play(1, settle=0)
        self.assertEqual((world.landings, {pr.state for pr in world.pulls.values()}), ([], {"OPEN"}))
        self.assertIn("refs/heads/lit/flight/main/faster", world.refs())  # nor does lit clean up after others
        self.assertEqual(self.notes(world, 1) + self.notes(world, 2), [])
        for line in "Hold #1: it is still a draft.", "Hold #2: it still needs an approving review.":
            self.assertIn(line, self.said(day))
        [note] = self.notes(world, 3)
        self.assertIn("its branch `lit/faster` has a name of the kind that lit gives its own", note)

    def test_a_branch_that_only_lit_may_update(self):
        """GitHub shows every pull request there as blocked. A rule that lit cannot read, but that never blocks
        one, is beside the point."""
        self.busy_day(self.day(pull(rules=("update", "copilot_code_review"))), 21, count=5)

    def test_random_days(self):
        """LANDING_SEEDS=300-400 plays more of them."""
        first, _, last = os.environ.get("LANDING_SEEDS", "1-6").partition("-")
        for seed in range(int(first), int(last or first) + 1):
            with self.subTest(seed=seed), tempfile.TemporaryDirectory() as tmp:
                day, hours = random_day(tmp, seed)
                self.addCleanup(day.world.close)
                self.check(day.play(hours))
                self.assertLessEqual(max(len(pr.comments) for pr in day.world.pulls.values()), 6, day.world.comments)

    # Attackers and switches

    def test_a_forged_record_lands_nothing_and_deletes_nothing(self):
        day = self.day(dispatch())
        world = day.world
        world.git("update-ref", "refs/heads/release", world.main)
        first, second = world.open(), world.open()
        day.play(1, until=lambda: world.record("train").get("flights"))
        [flight] = world.record("train")["flights"]
        said = world.git("show", "-s", "--format=%B", flight["tip"] + "^1")
        for n in first, second:
            world.label(n, off=True)  # nobody asks for either of them any more
        day.play(1, settle=0)
        self.assertEqual(world.record("train").get("flights"), None)
        stolen = world.git("rev-parse", world.commit(world.main, {"stolen": "yes\n"}, "evil") + "^{tree}")
        head = world.pulls[first].head
        for tree, labelled in (world.merge(world.main, head), False), (stolen, True):
            tip = world.git("commit-tree", tree, "-p", world.main, "-p", head, "-m", said)
            branch = f"lit/flight/main/{tip}"
            world.git("update-ref", f"refs/heads/{branch}", tip)
            world.start("workflow_dispatch", tip, branch, workflows=[world.workflows[-1]])
            world.advance(1500)
            if labelled:
                world.label(first)
                world.pulls[first].approved = False
            when = "2023-11-14T22:13:20+00:00"
            forged = dict(
                queue="lit", owed=["other.yml"],
                flights=[dict(members=[[first, head]], base=world.main, tip=tip, asks=1, started=when, asked=when)],
                sweep={b: dict(tip=tip, due=when, dropped=True)
                       for b in ("release", "main", f"codex/ci/lit-v1/{tip}/../../../../release")})
            record = world.git("commit-tree", world.tree(world.main), "-p", tip, "-m", json.dumps(forged))
            world.git("update-ref", "refs/heads/lit/train/main", record)
            code, out = world.lit(*day.options, "tick")
            self.assertEqual((code, world.landings, world.problems), (0, [], []), out)
            self.assertTrue(world.refs("refs/heads/release"))
            self.assertNotIn("other.yml", out)
        self.assertIn("Starting over", out)  # the second one holds what neither of its parents does

    def test_lit_takes_over_from_githubs_queue_and_hands_back(self):
        settings, through = github()
        _, own = pull()
        settings["lit"] = pull()[0]["lit"]
        day = self.day((settings, through))
        world, before = day.world, day.options
        rng = random.Random(11)
        for i in range(9):
            day.arrive(rng.uniform(0, 3 * 3600), "bad" if i == 2 else "good")
        day.play(3, until=lambda: "tip" in world.record() and world.now > 1_700_000_000 + 2400)
        self.assertTrue(world.refs("refs/heads/lit/ready"))
        other = world.open(ready=False, base="release")  # that branch keeps GitHub's queue
        pin = f"refs/heads/lit/ready/{other}"
        world.git("update-ref", pin, world.pulls[other].head)
        day.options = ("--context", "job:test", *own)
        refused, out = world.lit(*day.options, "tick")
        self.assertEqual(refused, 1, out)
        self.assertIn("Name the check of the full test", out)
        self.assertIn("tip", world.record())  # it left everything as it was
        world.queue, world.groups = None, {}  # someone turns GitHub's queue off
        day.play(3, until=lambda: world.record("train").get("flights") and world.now > 1_700_000_000 + 6000)
        self.assertEqual((world.record(), set(world.refs("refs/heads/lit/ready"))), ({}, {pin}))
        world.git("update-ref", "-d", pin)
        world.pulls.pop(other)
        world.queue = []
        day.options = before
        self.check(day.play(3))
        self.assertEqual(world.refs("refs/heads/lit/train"), {})


def main():
    """Started by itself, this file plays its days side by side."""
    names = [f"test_landing_days.LandingDays.{n}" for n in unittest.defaultTestLoader.getTestCaseNames(LandingDays)]
    names.sort(key=lambda name: "random" not in name)  # the longest first

    def play(name):
        start, here = time.time(), Path(__file__).parent
        done = subprocess.run([sys.executable, "-B", "-m", "unittest", name], cwd=here, capture_output=True, text=True)
        bad = done.returncode != 0
        print(f"{'FAILED' if bad else 'ok'} {name} ({time.time() - start:.0f}s){chr(10) + done.stderr if bad else ''}", flush=True)
        return bad
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        return any(list(pool.map(play, names)))


if __name__ == "__main__":
    sys.exit(main())
