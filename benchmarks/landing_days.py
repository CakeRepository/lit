"""Time how pull requests land on the same simulated days, without lit and with it.

python -m benchmarks.landing_days target/release/lit --days 6 --hours 6 --pulls 22 --minutes 20

On each day authors open pull requests at random moments and ask for them to land at once. Some fail their tests,
some only together with another one, and some test runs fail by chance. Whoever gets theirs back fixes it 15 minutes
later. Git, the merges and lit are real. GitHub is tests/landing_world.py, whose clock jumps to whatever happens
next. Its runners start at once and there are always enough of them, for every way of landing alike.
"""

import argparse
import os
import random
import statistics
import sys
import tempfile
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from landing_world import Job, Workflow, World
from test_landing_days import Day, dispatch, github


class Without(Day):
    """The same day without lit: after everything that happens, `act` does what people and GitHub do."""

    def __init__(self, world, act):
        super().__init__(world)
        self.act, self.out, self.turn = act, {}, None

    def play(self, hours, settle=48):
        world, end = self.world, self.world.now + hours * 3600
        while world.events and world.now < end + settle * 3600 and (world.now < end or self.busy()):
            world.step()
            self.act(self)
            self.repair()
        return self

    def line(self):
        """Who asked to land, passes and did not just come back, the one that waits longest first."""
        pulls = [(pr.ready, n) for n, pr in self.world.pulls.items() if pr.state == "OPEN"
                 and (n, pr.head) not in self.fixing and self.world.fit(pr.head)]
        return [n for _, n in sorted(pulls)]


def one_at_a_time(day):
    """GitHub merges only what holds main's newest commit, so one after the other is brought up to date."""
    world = day.world
    if day.turn and world.pulls[day.turn].state == "OPEN" and any(
            not run.done for run in world.rollup(world.pulls[day.turn].head)):
        return
    day.turn = None
    for n in day.line():
        pr = world.pulls[n]
        if world.holds(pr.head, world.main):
            pr.unknown = 0  # after a merge GitHub takes seconds to say whether the next one can be merged
            world.pull("PUT", pr, ["merge"], dict(sha=pr.head, merge_method="merge"))
        elif world.pull("PUT", pr, ["update-branch"], dict(expected_head_sha=pr.head))[0] == 202:
            day.turn = n
            return


def githubs_queue(day):
    """Whatever passes joins GitHub's merge queue. What that takes out goes back in after a look when
    it only failed by chance, and else after a fix."""
    world = day.world
    for n, pr in world.pulls.items():
        if not pr.removed:
            day.out.pop(n, None)
        elif n not in day.out:
            day.out[n] = pr.head
            tree = world.merge(world.main, pr.head)
            if tree and world.verdict(tree) == "SUCCESS":
                world.at(day.fix_after, pr.removed.clear)
            else:
                pr.labels.add("lit-returned")  # how `repair` knows
        elif day.out[n] != pr.head:
            pr.labels.discard("lit-returned")
            pr.removed.clear()
    for n in day.line():
        if n not in world.queue and not world.pulls[n].removed:
            world.queue.append(n)
            world.build_groups()


# How a way is played, what it needs of GitHub, and who acts or lit's options.
WAYS = {
    "one at a time, each brought up to date first": lambda test: (Without, dict(workflows=(Workflow(jobs=(test,)),)), one_at_a_time),
    "GitHub's merge queue": lambda test: (Without, github(test)[0], githubs_queue),
    "lit ahead of GitHub's merge queue": lambda test: (Day, *github(test), "--direct-context", "job:test", "--direct-drift", "none"),
    "lit's own queue": lambda test: (Day, *dispatch(test)),
    "lit's own queue, set to save test runs": lambda test: (Day, *dispatch(test), "--stack-depth", "0", "--no-early-boarding"),
}


def play(way, seed, args):
    rng = random.Random(seed)
    kind, settings, *how = WAYS[way](Job("test", 60 * args.minutes, flake=args.flaky))
    if kind is Day:
        chosen, *more = how
        how = ["--context", "job:test", *chosen, *more]
    elif settings.get("queue"):
        settings["builds"] = args.builds
    with tempfile.TemporaryDirectory() as tmp:
        world = World(tmp, seed=seed, **settings)
        try:
            day = kind(world, *how)
            for i in range(args.pulls):
                word = "good"
                if rng.random() < args.bad:
                    word = "bad"
                elif i and rng.random() < args.clashing:
                    word = f"clash {rng.randint(max(1, i - 3), i)}"
                day.arrive(rng.uniform(0, args.hours * 3600), word)
            day.play(args.hours)
            pulls = [pr for pr in world.pulls.values() if not pr.batch]
            waits = [(pr.merged - pr.ready) / 60 for pr in pulls if pr.merged]
            runs = sum(run.workflow is not world.home for run in world.runs)
            return waits, runs, world.problems + [f"#{pr.number} is still open" for pr in pulls if not pr.merged]
        finally:
            world.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("lit", type=Path)
    parser.add_argument("--days", type=int, default=6)
    parser.add_argument("--hours", type=float, default=6)
    parser.add_argument("--pulls", type=int, default=22, help="pull requests a day")
    parser.add_argument("--minutes", type=float, default=20, help="how long the tests take")
    parser.add_argument("--bad", type=float, default=0.08, help="share that fails its tests")
    parser.add_argument("--clashing", type=float, default=0.04, help="share that fails only together with another one")
    parser.add_argument("--flaky", type=float, default=0.02, help="share of test runs that fail by chance")
    parser.add_argument("--builds", type=int, default=5, help="how many entries GitHub's merge queue tests at once")
    parser.add_argument("--only", default="", help="only the ways whose names have this in them")
    parser.add_argument("--jobs", type=int, default=os.cpu_count())
    args = parser.parse_args()
    os.environ["LIT_BIN"] = str(args.lit.resolve())
    print(f"{args.days} days of {args.hours:g} hours with {args.pulls} pull requests, whose tests take {args.minutes:g} minutes.\n"
          "Minutes from asking for it to being on main, a pull request's own tests included:\n")
    print(f"{'':46}{'half':>8}{'nine in ten':>13}{'mean':>7}{'test runs each':>16}")
    with ProcessPoolExecutor(args.jobs) as pool:
        ways = [way for way in WAYS if args.only in way]
        days = {way: [pool.submit(play, way, seed, args) for seed in range(args.days)] for way in ways}
        for way, found in days.items():
            waits, runs, problems = zip(*(day.result() for day in found))
            waits = sorted(wait for day in waits for wait in day)
            at = [waits[min(len(waits) - 1, int(share * len(waits)))] for share in (0.5, 0.9)]
            print(f"{way:46}{at[0]:8.0f}{at[1]:13.0f}{statistics.mean(waits):7.0f}{sum(runs) / len(waits):16.1f}", flush=True)
            for problem in sum(problems, []):
                print(f"  {problem}")


if __name__ == "__main__":
    main()
