# Run a GitHub Actions merge queue

[lit-lander](../README.md) · [All guides](../README.md#guides)

Start with [the installation and first PR](../README.md#land-pull-requests). The built-in queue needs lit v0.1.30 or later. The executable is `lit`. This guide covers the default setup, plus the changes you need if a GitHub App runs it.

## What happens to a pull request

1. Its own checks run as always. In the meantime lit merges it with the others that wait, on top of the branch and of the batches ahead of it, and runs your tests on the result.
2. Once that batch has passed, and each pull request in it has passed its own checks and has the reviews that the branch asks for, lit lands them all. The tree that lands is the tree that was tested. (GitHub does the merging, one by one. Should it refuse one in the middle, the ones before it have landed without the rest of their batch, and lit tests the branch by itself.) A pull request that already holds the newest commit of the branch needs no batch and lands as soon as its own checks pass.
3. When a batch fails, lit tests smaller parts of it until it knows whose fault it is, and the others land. A pull request that fails twice on its own goes back to its author, unless the branch fails without it too. It gets the label `lit-returned` and a comment that names the failed check. After the next push lit takes it again.
4. If something else keeps a pull request from landing, such as a conflict with the branch or an open review thread, lit says so in a comment and keeps that comment current. It does not repeat what GitHub shows already: that the pull request is a draft, that an approval is missing or that one of its own checks failed.

Take the label off, and the pull request leaves the queue. lit looks at the queue whenever a label, a push, an approval or the end of a test changes it, and otherwise once an hour. Some things GitHub tells nobody, for example that a review thread was resolved. If you don't want to wait for the hour then, take the label off and put it on again.

A pass of lit that is cancelled or dies does no harm: everything lit knows is in the repository, under `refs/heads/lit/`, and the next pass goes on from there.

## How long it takes

The table compares six-hour simulated days. Pull requests arrive at random, tests take 20 minutes, 8% of PRs are broken, 4% break only in combination, and 2% of test runs fail by chance. Times run from labeling to landing, including the PR’s own checks.

| | 22 pull requests: half land within | 9 in 10 within | test runs each | 120 pull requests: half land within | 9 in 10 within | test runs each |
| --- | --: | --: | --: | --: | --: | --: |
| One at a time, each brought up to date first | 126 | 207 | 2.2 | 1186 | 2145 | 2.3 |
| GitHub's merge queue, 5 builds at once | 43 | 76 | 2.2 | 151 | 225 | 2.3 |
| GitHub's merge queue, 20 builds at once | 42 | 76 | 2.2 | 44 | 77 | 2.5 |
| lit | 25 | 60 | 2.1 | 42 | 79 | 1.7 |

Each lit column covers six simulated days with real Git and lit. The GitHub simulator starts every runner immediately. [benchmarks/landing_days.py](../benchmarks/landing_days.py) repeats the experiment with your own numbers. The queue has also landed synthetic pull requests on GitHub, including a batch tested through Actions. Performance on a busy repository remains unmeasured.

## What to know before you use it

- **Who can land.** Everyone who may set labels can have a pull request landed, within the rules of the branch. With `--land squash` or `--land merge`, one of which `lit init` picks, GitHub does the merging and applies those rules itself.
- **What runs where.** lit's own job can write to the repository and never runs code of a pull request. Your tests run in jobs beside it, with the permissions that each job asks for. A job that asks for none, in a workflow where others do, would get theirs too in a batch. Where `lit init` finds one, it puts `permissions:` at the top of that workflow or says that you should.
- **What it leaves to you.** lit never takes a pull request from a fork, since a batch runs with your secrets. Merge those by hand. The same goes for a pull request that changes a workflow, which a workflow's own token may not push. Branches that begin with `lit/` are lit's own, so a pull request from one has to be opened again from another. One by Dependabot runs without your secrets by itself, but with them in a batch, so look at the update before you set the label.
- **Pushes by others.** When someone pushes to the branch or merges by hand, lit has to test its batches again on top of that. If this happens more often than your tests take, nothing of lit's can land. Its runs then fail and say so.

- **Runner time.** Each batch adds a test run. The coordinator runs on events and a schedule. To trade some speed for fewer runs, set `stack-depth: 0` and `early-boarding: false` in `lit.yml`.

- **What it asks of the tests.** For a batch your test workflow runs with the event `workflow_dispatch`, not `pull_request`. `lit init` lists the lines where that can matter.
- **When configuring dispatch by hand.** Keep the queue workflow in its own file. For example, dispatch `lit.yml` and have it call `ci.yml`. Lit excludes the dispatcher's own runs when looking for a pull request's checks, so pointing `dispatch` at the PR test file can leave the queue waiting for a check that already ran.
- **When your tests change.** `lit.yml` names the workflows that test a batch, and lit waits for no others unless the branch requires what they report. After you add or rename one, delete `lit.yml` and run the command that its first lines give.
- **Quiet repositories.** When nothing happens in a public repository for 60 days, GitHub switches off its workflows that have a clock, and `lit.yml` is one. Enable it again on the Actions page.
- **To stop it,** disable the workflow `lit` on the Actions page. To remove it, delete `lit.yml` and the branches that start with `lit/`. To move to a newer lit, install that and run `lit init --update`.

If your repository has GitHub's merge queue and only a few pull requests a day, that queue is all you need. If it has the queue and many pull requests, lit can also [batch ahead of it](../README.md#batch-ahead-of-githubs-merge-queue).

## With a GitHub App

Branch rules can prevent the workflow token from updating a branch. GitHub also limits the workflow events that token can trigger, so `lit.yml` names workflows to start `after` landing. An App can run the coordinator with its own permissions. Start with [the protected batcher workflow](../README.md#batch-ahead-of-githubs-merge-queue). For a check outside GitHub Actions use `check:NAME` in `context`.

- Add `queue: lit` to its inputs, and in `context` name your tests as `workflow:CI`, or as `job:tests` for one job.
- Also start the workflow on `pull_request_target`, with `types: [labeled, unlabeled, synchronize, edited, ready_for_review, converted_to_draft, closed]`. Otherwise a pull request waits for the clock until lit notices it.

Every batch is then a pull request that lit opens and that your checks run on like on any other. A check that the branch requires has to report there as well, whoever it comes from: without it the batch does not land, and lit says which one is missing. By default lit pushes the tested commit itself, which needs the App on the bypass list of a branch that has rules. With `land: squash` or `land: merge` GitHub merges each pull request instead. A branch that asks for a linear history needs `land: squash`, since what lit pushes itself has merge commits in it. `lit intake --help` explains the options, and the [action](../actions/batcher/action.yml) the inputs that go with them.
