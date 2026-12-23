# What lit has proven on real PRs

Checked Nov 29 2026, and the rows that name later dates on Dec 22 2026, against the first repository that lands through lit, a large private monorepo with web,
SQL, .NET and mobile test suites. Its PR numbers and links are left out because the repository is private.
"Proven" means measured on real PRs and repeatable; "partly" means measured and only part of the claim holds;
"unproven" means built and tested only on synthetic data so far. Update this page when a number changes.

| Claim | Status | Evidence |
|---|---|---|
| lit combines concurrent PRs into the same tree they really produced | Proven | 100 consecutive merged PRs, replayed in 133 windows of 2, 5, 10 and 25 consecutive PRs, first with the Python reference (Nov 26) and again with the v0.1.5 binary (Nov 29). Every window gave the tree main had after those PRs, and none held a PR. 89 of the 99 later PR heads lacked the PR merged just before them, so these were truly concurrent changes. |
| Assembly is fast | Proven for assembly | 25 real PRs assembled in a median 7.2 s with the v0.1.5 binary, and 7.4 s with the Python reference on the same machine. Two PRs took 5.9 s, so most of that time does not grow with the batch. This is lit's own work only, not CI. |
| Independent PRs skip three-way merging | Proven | 21 of the 99 pairs went through the disjoint fast-import path, all with the right tree, in both replays. |
| Declaration-level merges resolve overlaps Git can't | Unproven on real PRs | No window in this history needed one. `tests/test_end_to_end.py` checks them end to end on synthetic PRs against a local stand-in for GitHub; it found a gap with renamed functions, fixed in #38. |
| A passing batch lands on main without GitHub's merge queue | Proven | Since Nov 26 at 22:01 UTC, nine PRs landed as lit batch commits pushed straight to main after their full batch validation passed. Changes to CI workflows and one product area still take the merge queue, by the repository's own rules. |
| One queue run lands many PRs | Proven | Four batches of 2 or 3 PRs landed with one merge-group run each: Nov 25 (3 PRs), Nov 26 (2, then 3) and Nov 28 (2). The other 41 of the 45 batches that landed from Nov 24 to 29 held one PR each. |
| PRs land faster | Partly | Since direct landing went live, 21 PRs took a median 21.5 min from checks passing (or the ready label, if later) to merged. Before lit batched anything, 118 PRs through GitHub's merge queue (Nov 22 to 24) took a median 51.4 min from checks passing to merged. Four direct landings on Nov 27 took 4 to 9 min, the fastest 4m22s. On Nov 28 five dependency updates became ready within 45 minutes; lit opened mostly one batch at a time, and they took 25 to 112 min. From Dec 8 to 22, 357 PRs took a median 26.7 min and nine in ten landed within 78.5. The 30% that landed directly took a median 0.4 min and the batched ones 37.8. The two-minute goal is not met. |
| lit's own merge queue lands PRs without GitHub's (`lit init`, `lit intake --queue lit`) | Unproven on real PRs | The binary runs through simulated days in CI (`tests/test_landing_days.py`): real Git and merges against a local stand-in for GitHub that fails tests by chance, loses requests, kills passes and has people push at bad moments. Every landing ended on a tree that had passed the required checks, except where GitHub refused a merge in the middle of a batch: lit then tested the branch by itself. Nothing was left waiting. On the days in the README's table with 22 PRs, half of them landed within 25 min of getting the label, their own 20-minute tests included, and within 43 with GitHub's queue. |
| A failing batch isolates a broken change or an incompatible pair | Proven on replay, seen in production | [Replay](../benchmarks/replay_failures.py), lit v0.1.0, three nested windows of 5, 10 and 25 changes with injected failures on historical PRs. All 12 final trees matched the independent Git result. One broken change took 5, 5 and 7 test runs. A pair that failed only together took 4, 5 and 6 in either order. The earlier member stayed and the later one was held. Each passing control took one test run. In production on Nov 26, failed batches were split: three PRs from them landed, and three PRs whose own revisions failed alone were held until new commits passed. On Nov 28 a three-PR batch failed two web tests; lit split it, and all three PRs landed in later batches. How often this happens and how much time it saves is not measured yet. Since v0.1.5, lit sends a PR that fails alone back to its author (#100); no PR has needed that yet. |
| `--max-batch auto` sizes batches from the red share | Unproven | The batcher has run with it since Nov 25, but no run records it changing a batch's size. |
| Test records skip work that can't have changed | Proven when inputs are unchanged | In batches that landed directly: on Nov 27 the web suite ran 19 of 1,192 files and reused 1,173 (98%), auditing 17, and two .NET suites ran 4 of 132 and 1 of 43 test classes. On Nov 28 one batch ran 158 of 1,192 files (87% reused). The first batch after a web dependency update reused none, because every file's recorded inputs had changed, and lit said so in the run. One Nov 27 batch skipped the product checks entirely, because its PR's own full run had already covered the same tree. |
| Signed test results from other machines count as proof | Unproven | Built (proof pack/sign/take, audit book) but not used in production: no signing machines are set up. |
| Land re-runs only the tests where changes overlap | Unproven | Still in shadow mode in the merge queue: lit records its decision next to the full run, and no merge has used it. |
| lit's actions leave a self-hosted runner cleanable | Proven in CI | The `action-hygiene` job runs both actions as root in a Debian Python 3.13 container over a checkout owned by another user, and passed on main on Nov 29. See [the Nov 25 incident](incidents/2026-11-25-runner-breakage.md). |

## How to check again

The tree replay needs only a bare copy of the repository, shallow is fine, and pushes nothing:

```sh
git clone --bare --depth 400 https://github.com/OWNER/REPO.git replay.git
python -m benchmarks.replay_history replay.git --merges 100 --sizes 2,5,10,25
```

The simulated days need only a build of lit:

```sh
python -m benchmarks.landing_days target/release/lit --days 6 --hours 6 --pulls 22 --minutes 20
```

Add `--lit PATH` to the replay above to run it with a lit binary instead of the Python reference. It exits 1 if any window's tree
differs from the branch. Landing times run from the success of the PR's required check on its final commit, or
from its ready label if that came later, to its merged time on GitHub. Batch and reuse counts come from the
repository's PR records and its batch validation job logs.
