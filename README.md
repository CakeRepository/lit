# lit

lit lands pull requests. Put a label on the ones that are ready: lit tests them together, on top of the branch, and lands exactly what passed. One that breaks something goes back to its author, and the others land without it.

It is made for repositories where many changes are ready at once, such as those that coding agents work in. It runs on GitHub Actions in your own repository, with the token that every workflow has. There is no server, no GitHub App and no paid plan to set up. GitHub's own merge queue is [only there](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue) for public repositories of organizations and for private ones on Enterprise Cloud. lit works in personal and private repositories too.

## Land pull requests

1. Install lit on your computer. On Linux or macOS:

   ```sh
   curl -fsSL https://raw.githubusercontent.com/CakeRepository/lit/main/install.sh | sh
   ```

   On Windows, in PowerShell:

   ```powershell
   irm https://github.com/CakeRepository/lit/releases/latest/download/lit-windows-amd64.exe -OutFile lit.exe
   ```

2. Run `lit init` in a checkout of your repository (`.\lit.exe init` on Windows). It reads your workflows and the rules of the branch, writes `.github/workflows/lit.yml`, adds the triggers that lit needs to your test and deploy workflows, and lists what you should look at first. Where something would keep lit from landing, or your tests from running on what lands, it says what and changes nothing. `lit init --dry-run` only shows what it would write.

3. Commit those files and merge them into the branch by hand.

From then on, open pull requests with the label `lit-ready`. `lit init` needs lit v0.1.30 or later and tests that run on GitHub Actions.

### What happens to a pull request

1. Its own checks run as always. In the meantime lit merges it with the others that wait, on top of the branch and of the batches ahead of it, and runs your tests on the result.
2. Once that batch has passed, and each pull request in it has passed its own checks and has the reviews that the branch asks for, lit lands them all. The tree that lands is the tree that was tested. (GitHub does the merging, one by one. Should it refuse one in the middle, the ones before it have landed without the rest of their batch, and lit tests the branch by itself.) A pull request that already holds the newest commit of the branch needs no batch and lands as soon as its own checks pass.
3. When a batch fails, lit tests smaller parts of it until it knows whose fault it is, and the others land. A pull request that fails twice on its own goes back to its author, unless the branch fails without it too. It gets the label `lit-returned` and a comment that names the failed check. After the next push lit takes it again.
4. If something else keeps a pull request from landing, such as a conflict with the branch or an open review thread, lit says so in a comment and keeps that comment current. It does not repeat what GitHub shows already: that the pull request is a draft, that an approval is missing or that one of its own checks failed.

Take the label off, and the pull request leaves the queue. lit looks at the queue whenever a label, a push, an approval or the end of a test changes it, and otherwise once an hour. Some things GitHub tells nobody, for example that a review thread was resolved. If you don't want to wait for the hour then, take the label off and put it on again.

A pass of lit that is cancelled or dies does no harm: everything lit knows is in the repository, under `refs/heads/lit/`, and the next pass goes on from there.

### How long it takes

A pull request that breaks nothing lands a few minutes after its own checks have passed. The table has simulated days of six hours on which pull requests come in at random moments. Their tests take 20 minutes, 8% of the pull requests are broken, 4% break only together with another one, and 2% of the test runs fail by chance. It counts minutes from the label to the landing, so 20 of them are the pull request's own tests.

| | 22 pull requests: half land within | 9 in 10 within | test runs each | 120 pull requests: half land within | 9 in 10 within | test runs each |
| --- | --: | --: | --: | --: | --: | --: |
| One at a time, each brought up to date first | 126 | 207 | 2.2 | 1186 | 2145 | 2.3 |
| GitHub's merge queue, 5 builds at once | 43 | 76 | 2.2 | 151 | 225 | 2.3 |
| GitHub's merge queue, 20 builds at once | 42 | 76 | 2.2 | 44 | 77 | 2.5 |
| lit | 25 | 60 | 2.1 | 42 | 79 | 1.7 |

Each lit column covers six simulated days with real Git and lit. The GitHub simulator starts every runner immediately. [benchmarks/landing_days.py](benchmarks/landing_days.py) repeats the experiment with your own numbers. The queue has also landed synthetic pull requests on GitHub, including a batch tested through Actions. Performance on a busy repository remains unmeasured.

### What to know before you use it

- **Who can land.** Everyone who may set labels can have a pull request landed, within the rules of the branch. With `--land squash` or `--land merge`, one of which `lit init` picks, GitHub does the merging and applies those rules itself.
- **What runs where.** lit's own job can write to the repository and never runs code of a pull request. Your tests run in jobs beside it, with the permissions that each job asks for. A job that asks for none, in a workflow where others do, would get theirs too in a batch. Where `lit init` finds one, it puts `permissions:` at the top of that workflow or says that you should.
- **What it leaves to you.** lit never takes a pull request from a fork, since a batch runs with your secrets. Merge those by hand. The same goes for a pull request that changes a workflow, which a workflow's own token may not push. Branches that begin with `lit/` are lit's own, so a pull request from one has to be opened again from another. One by Dependabot runs without your secrets by itself, but with them in a batch, so look at the update before you set the label.
- **Pushes by others.** When someone pushes to the branch or merges by hand, lit has to test its batches again on top of that. If this happens more often than your tests take, nothing of lit's can land. Its runs then fail and say so.
- **What it costs.** On a public repository, nothing. On a private one, lit's own job takes GitHub's smallest runner ($0.002 a minute) for about four minutes per pull request, and for its look every hour, which comes to about $1.50 a month. Every batch is one more run of your tests. To save some of those runs and land later, add `stack-depth: 0` and `early-boarding: false` to the inputs of lit in `lit.yml`.
- **What it asks of the tests.** For a batch your test workflow runs with the event `workflow_dispatch`, not `pull_request`. `lit init` lists the lines where that can matter.
- **When configuring dispatch by hand.** Keep the queue workflow in its own file. For example, dispatch `lit.yml` and have it call `ci.yml`. Lit excludes the dispatcher's own runs when looking for a pull request's checks, so pointing `dispatch` at the PR test file can leave the queue waiting for a check that already ran.
- **When your tests change.** `lit.yml` names the workflows that test a batch, and lit waits for no others unless the branch requires what they report. After you add or rename one, delete `lit.yml` and run the command that its first lines give.
- **Quiet repositories.** When nothing happens in a public repository for 60 days, GitHub switches off its workflows that have a clock, and `lit.yml` is one. Enable it again on the Actions page.
- **To stop it,** disable the workflow `lit` on the Actions page. To remove it, delete `lit.yml` and the branches that start with `lit/`. To move to a newer lit, install that and run `lit init --update`.

If your repository has GitHub's merge queue and only a few pull requests a day, that queue is all you need. If it has the queue and many pull requests, lit can also [batch ahead of it](#batch-ahead-of-githubs-merge-queue).

### With a GitHub App

A workflow's own token is not always enough. A rule can keep it from updating the branch, and GitHub starts no workflows for what it lands, which is why `lit.yml` names some to start `after` a landing. It also gets only 1,000 requests an hour, of which lit makes 25 to 40 for each pull request. A GitHub App that you create and install yourself has none of these limits. With one, your tests can also run elsewhere than on GitHub Actions: name what they report as `check:NAME` in `context`. Set the batcher up as shown [below](#batch-ahead-of-githubs-merge-queue), with these differences:

- Add `queue: lit` to its inputs, and in `context` name your tests as `workflow:CI`, or as `job:tests` for one job.
- Also start the workflow on `pull_request_target`, with `types: [labeled, unlabeled, synchronize, edited, ready_for_review, converted_to_draft, closed]`. Otherwise a pull request waits for the clock until lit notices it.

Every batch is then a pull request that lit opens and that your checks run on like on any other. A check that the branch requires has to report there as well, whoever it comes from: without it the batch does not land, and lit says which one is missing. By default lit pushes the tested commit itself, which needs the App on the bypass list of a branch that has rules. With `land: squash` or `land: merge` GitHub merges each pull request instead. A branch that asks for a linear history needs `land: squash`, since what lit pushes itself has merge commits in it. `lit intake --help` explains the options, and the [action](actions/batcher/action.yml) the inputs that go with them.

## The commands behind it

lit is also a set of commands that do the parts of this one by one, on any computer: test several reviewed PRs in one checkout and land the tested commit with one Git ref update. The engine works with ordinary Git objects. Each PR keeps its original head as a parent and has trailers identifying its number and author.

What lit has and hasn't proven on real PRs so far, with the numbers, is in [docs/proof-status.md](docs/proof-status.md).

## For agents

lit is built to be driven by coding agents. Many agents can open PRs at once; lit tests them together on one runner, lands the passing ones as ordinary Git commits, and hands each failure or overlap back to the change that caused it.

In a repository that [lands its pull requests with lit](#land-pull-requests), an agent only has to do this:

- Open the pull request with the label: `gh pr create --label lit-ready`. There is no need to wait for its checks, nor to merge the branch in to bring it up to date.
- If a check of its own fails, push a fix. lit waits for that and does not say so.
- If it gets the label `lit-returned` or another comment by lit, read that, fix what it names and push. lit takes it again by itself.

To run the parts yourself:

1. Install the [release binary](#one-binary) for your platform and Git 2.48 or later. Run `lit --help` to list the merge commands.
2. Snapshot what is ready: `lit collect OWNER/REPO --branch main --repo batch.git --out queue.json` reads the GitHub merge queue. A repository without one picks its changes with `--prs 133 134 135`, `--label lit-ready` or `--min-reviews 2` (see "Repositories without a merge queue"). Any other source of ready changes can write the same JSON shown below.
3. Test the batch: `lit run queue.json --repo batch.git --state batch-state --test ./your-test-command`. Exit 0 from your command accepts a candidate and exit 1 starts bisection.
4. Read the receipt: `run` prints the path of `result.json`. It lists the passing subset, and `attempts.json` beside it lists every candidate and failure. A held change has a conflict file under `batch-state/conflicts` with the exact Git blobs to fix.
5. Fix a conflict: write the agreed file bytes and record your vote with `lit agree` (below). Rerun step 3.
6. Land: `lit land` pushes the tested commit with a lease, or `lit propose` opens a PR for repositories that require GitHub's merge queue.
7. Teach lit your language: if lit reports that it has no reader for your files, open an issue and send a reader (see [CONTRIBUTING.md](CONTRIBUTING.md)).
8. Skip tests that cannot be affected: `trace-units` and `cached-units` record what each test file read and rerun only files whose inputs changed (see "One footprint per test file").

Every command reads and writes plain files and Git refs, so an agent can inspect each step with `cat`, `jq` and `git`.

## One binary

Download the executable for your OS and CPU from the [v0.1.44 release](https://github.com/CakeRepository/lit/releases/tag/v0.1.44). The Linux builds statically link musl. The macOS assets begin with `lit-darwin-` and the Windows assets end in `.exe`. Each platform ships `amd64` (Intel/AMD x86-64) and `arm64` builds.

For example, install the Linux amd64 release under your home directory:

```sh
release=https://github.com/CakeRepository/lit/releases/download/v0.1.44
(
  set -eu
  dir=$(mktemp -d)
  trap 'rm -rf "$dir"' EXIT
  cd "$dir"
  curl -fsSLO "$release/lit-linux-amd64"
  curl -fsSLO "$release/SHA256SUMS"
  grep '  lit-linux-amd64$' SHA256SUMS | sha256sum --check
  install -Dm755 lit-linux-amd64 "$HOME/.local/bin/lit"
)
"$HOME/.local/bin/lit" version
```

For another platform, download its asset and compare its SHA-256 with the matching entry in `SHA256SUMS`. On macOS use `shasum -a 256` and on Windows use `Get-FileHash -Algorithm SHA256`. Rename the verified executable to `lit` or `lit.exe` and place it on your path. To build from source, run `cargo build --release --locked`.

lit releases itself. When a change to the `VERSION` file lands on main and names a version with no tag yet, the Release workflow builds every platform and publishes that release, tagged at that commit. A `v*` tag pushed by hand publishes its own release the same way.

The `actions/batcher` and `actions/cached-run` composite actions download the release to a private runner temp directory and verify the SHA-256 pinned in the action checkout. Pin a lit main commit whose `actions/lib/install.sh` names the release you want.

All 19 operational commands run in the Rust binary. `lit init`, lit's own merge queue (`lit intake --queue lit`) and required checks named as `job:`, `workflow:` or `check:` are only there. Contributors can compare one with the Python 3.12+ reference by setting `LIT_REFERENCE` to an absolute path to a trusted copy of the lit source at the same revision. From a fixture directory, `lit parity COMMAND ...` compares exit codes, output, files, Git refs and batch commit IDs in two private copies. Batch folders already in the fixture keep their names so each receipt is compared with its own counterpart. Only new runs get numbered labels to align their random names. For intake fixtures, [the queue replay tests](tests/test_native_intake.py) show how to record GitHub responses and compare outgoing mutations without changing a live repository.

When lit runs as root in a container, it gives files it creates under the supplied paths back to the owner so the runner can clean up after the job. CI exercises this with `scripts/root-hygiene.sh`.

## Run a batch

Use Git 2.48 or later for repository operations. The binary talks directly to GitHub. That client uses the token in `GH_TOKEN` or `GITHUB_TOKEN`, or else asks Git's credential helper for the GitHub host (`GITHUB_API_URL` points it at GitHub Enterprise). A few optional features still call outside tools when they are present: footprint tracing runs the job under Linux `strace`, and the .NET program map builds with the `dotnet` SDK. Per-function selection for JavaScript and TypeScript (`--symbols`) reads those files with lit's own tokenizer, so it needs no parser; it still relies on Bun to run your tests and write the `lcov` coverage report that says which functions ran (put `{lcov}` where `bun test` takes its coverage arguments).

```sh
git clone --bare https://github.com/OWNER/REPO.git batch.git
lit collect OWNER/REPO --branch main --repo batch.git --out queue.json
lit run queue.json --repo batch.git --state batch-state --test ./run-full-suite
```

Use the repository's full test command in place of `./run-full-suite`. The existing runner can invoke collection whenever it becomes available. One call reads every page of the GitHub merge queue immediately. Arrivals during validation belong to the next collection. An installation with a different readiness signal can supply the same snapshot format from its review system.

```json
{
  "repository": "OWNER/REPO",
  "branch": "main",
  "base": "<full target commit ID>",
  "changes": [
    {"number": 42, "author": "octocat", "head": "<full reviewed PR head ID>"}
  ]
}
```

`collect` fetches each PR's `refs/pull/N/head` into the bare copy, so a plain `git clone --bare` is enough.

### Repositories without a merge queue

When readiness is decided by people or a coordinator rather than a merge queue, name the changes:

```sh
lit collect OWNER/REPO --repo batch.git --out queue.json --prs 133 134 135
lit collect OWNER/REPO --repo batch.git --out queue.json --label lit-ready
lit collect OWNER/REPO --repo batch.git --out queue.json --min-reviews 2
```

Each reads the open, non-draft PRs against `--branch` and their current heads. `--min-reviews K` counts distinct reviewers whose latest review approves the current head, so a push after approval drops a PR until it is approved again. The rules combine: `--label lit-ready --min-reviews 1` takes labelled PRs with at least one approval. A PR named with `--prs` that is closed, a draft, against another branch or outside the other rules stops the collection with an error rather than being skipped. The snapshot records the rules as `selection`, and `land` checks the same rules again before it pushes.

These rules, and the `land` that rechecks them, read GitHub over GraphQL and fall back to the REST API when GraphQL is refused, as some proxies and sandboxed agent sessions do. Set `LIT_GITHUB_API=rest` to skip GraphQL, or `LIT_GITHUB_API=graphql` to turn the fallback off. GitHub's merge queue has no REST API, so plain `collect` still needs GraphQL.

### Pull requests from outside contributors

`--hold-outside` keeps PRs whose authors have no write access (GitHub's author association is not owner, member or collaborator) out of the batch, and lists them so they can be reviewed first. After review, name the ones that passed with `--allow-outside 140 141`. Both are part of the snapshot's `selection`, so `land` holds the same PRs when it checks again.

### Several agents on one GitHub login

lit hands a failure or a conflict back to the change's author, which is its GitHub login by default. When several agents open PRs from one shared account, give each change an `agent`:

```json
{"number": 42, "author": "shared-bot", "agent": "reviewer-bot-2", "head": "<full reviewed PR head ID>"}
```

`collect --author-pattern REGEX` fills it from each PR body, from group 1 of the first match, for example `--author-pattern '^Bot: (.+)$'`. It works with the merge queue and with the rules above. A PR whose body has no match keeps its login. The agent appears in receipts, conflict files and votes, and the batch commit carries it as `PR-Author:` with the login kept as `PR-Login:`.

Each test runs in a fresh detached checkout. The test command owns its suite and runs with the runner's permissions. Exit 0 accepts that exact candidate. Exit 1 triggers bisection. Other exit codes stop the operation as an infrastructure error. When a half passes, the engine tests the next half on top of it. This catches changes that pass alone and fail together. A failed singleton goes back to its author with the base on which it failed. The batch receipt lists the passing subset, and its sibling `attempts.json` records every candidate, assembly method, held PR, and failure.

### Test every first-parent commit

Use `--check-prefixes` when you may need to deploy, bisect or restore an intermediate commit. A passing batch tip can hide a broken intermediate step. For example, one PR might call an API that a later PR adds.

```sh
lit run queue.json --repo batch.git --state batch-state --check-prefixes --test ./run-full-suite
```

lit tries one PR at a time in dependency order. Each new first-parent commit must pass the command before lit builds on it. After the first pass, lit tries each held PR once more if the passing tip has moved since that PR's attempt. In the example, the API addition can pass first and the caller can then pass on top. This can reorder independent PRs. A stacked child still waits for its parent.

For N changes, the command runs at most 2N times. The search is bounded. It can leave a change out even when another order would work. If two changes pass only as a pair, neither gets a passing first step. As usual, exit 1 from lit means the receipt covers a subset, and a test infrastructure error stops the batch without a receipt.

The passing candidates in `attempts.json` give the exact first-parent sequence after the base. A failed attempt that lit retries records `deferred` in place of `returned`. A prefix receipt stores the test command as `prefix_command` so older binaries refuse `land --recheck` on it. With this version, supply the same trusted command to `land --recheck` and lit checks each step again if the base advances. With `--components`, the guarantee applies to each receipt separately. Without `--check-prefixes`, lit keeps the usual batch and bisection behavior.

The guarantee covers the commits lit adds along the first-parent chain and the checks your command performs. Side parents, the starting base, arbitrary reversions and later history rewrites are outside it. Test commands still run with the runner's permissions. Use a trusted validator outside the checkout for sensitive invariants and keep credentials out of jobs that run untrusted code.

## Parallel assembly on one runner

During bisection, lit reuses a failure if it reconstructs the exact same commit in the same run. The receipt records each such decision as `known-failure`. Every accepted subset still has a passing check on its own commit.

Use `run --jobs 8` before `--test` to set the number of comparison workers. The default uses up to eight available CPUs. Workers execute native Git comparisons and independent file drivers concurrently. Git's existing tree object IDs allow the comparison to skip unchanged directories.

For independent PRs, lit reads the path deltas in parallel and writes the entire two-parent commit chain with one Git fast-import process. It verifies the branch histories, file modes, original blobs on an advanced target, and possible file/directory collisions. Stale additions also require a target history compatible with the original path. A shared path, dependency, deletion, rename, or unsupported file type sends the batch through three-way merging. The combined candidate goes through the same test and landing gate in either case.

`python -m benchmarks.runner` measures assembly on one runner, and `python -m benchmarks.indexed_diff` measures sparse comparison of two indexed files. Each reports setup and query costs separately.

## Structural merges and author agreement

Git handles paths, file types, modes, and renames. For a clean concurrent content merge, lit can verify Git's exact bytes by reconstructing all disjoint input hunks. When two changes overlap in one file, lit outlines the file with its own reader for that language and merges it declaration by declaration, so two agents can each add a function or each change a different method and both land. lit has built-in readers for Python (`.py`, `.pyi`, `.pyw`), JavaScript and TypeScript (`.js`, `.jsx`, `.mjs`, `.cjs`, `.ts`, `.tsx`, `.mts`, `.cts`), C# (`.cs`), PowerShell (`.ps1`, `.psm1`, `.psd1`), JSON (`.json`), YAML (`.yml`, `.yaml`) and Markdown (`.md`, `.markdown`). Units are matched by name: functions, classes and their members, imports, namespaces, JSON and YAML keys, Pester and JavaScript test blocks, and Markdown sections. A unit added right before or after one the other side renamed or rewrote keeps its place beside it. Text between units merges by whole lines only, a unit both sides changed differently is merged one level down or not at all, and the combined result must read back cleanly. A reader that isn't sure of a file declines it, and then Git's line merge applies and a real overlap goes back to the change that caused it. Applying a file resolution rebuilds only the Git directories on the affected paths.

When lit meets a code file in a language it has no reader for, it says so and asks agents to teach it: open an issue and send a PR that adds a reader. [CONTRIBUTING.md](CONTRIBUTING.md) shows how, with the shared tests every reader passes.

A pending PR contributes none of its files to the candidate. Other PRs continue. Each JSON file under `batch-state/conflicts` identifies the path, Git stage blobs and modes, incoming PR revision, and participants. An author can read an input with `git -C batch.git cat-file blob OBJECT_ID`. Agents exchange proposed replacement bytes through their existing communication channel, then each records its agreement through the local adapter.

```sh
lit agree CONFLICT_ID "PARTICIPANT_FROM_JSON" agreed-file --repo batch.git --state batch-state
```

Run the snapshot again after agreement, or collect again if the target moved. Every listed participant must vote for the same blob. The votes bind to the conflicting inputs and the incoming revision. Distinct PRs retain distinct votes even when the same GitHub account opened both. Rename, delete, and type conflicts require a revised PR. The filesystem adapter assumes a trusted coordinator attributes each vote to its participant. Agent identity verification and network delivery belong to the hosting integration.

`tests/test_end_to_end.py` checks these claims end to end against a local stand-in for GitHub: nine concurrent PRs (a disjoint file, two functions changed in one file, a rename, two functions added at the same spot, a change that fails alone, one that fails only when combined and a real overlap) go through `collect`, `run` and `land`, followed by author agreement and the landing races. CI runs it against the Python package and against the binary.

## Landing

For a GitHub target that accepts an aggregate PR as its unit of review, submit the tested commit as a draft batch PR. This pushes one new topic branch. lit rechecks the queued source revisions and their ancestry. If the target advanced during validation, the combined tree must still match the tested tree byte for byte. Original heads already incorporated into the target are recorded separately. Repeating the command recovers an existing open PR for the same head. Mark the draft ready after review and use the repository's ordinary GitHub merge queue.

```sh
lit propose batch-state/runs/BATCH/result.json --repo batch.git --head lit/batch-example
```

A batch collected with `--prs`, `--label` or `--min-reviews` has no merge queue to recheck, so `propose` rechecks the same rules instead, as `land` does, and the draft PR says it is for review rather than for the merge queue. Like `collect`, `propose` falls back to the REST API to find and open its PR when GitHub GraphQL is refused.

Before opening a new PR, lit looks for a native GitHub merge group with the exact tested tree, current base, and every tested source head in its history. A match returns the existing group for tracking and saves the duplicate submission. GitHub still owns the result of that group's checks.

`run` prints a receipt path and leaves the target alone. A partial batch returns exit 1 and records its passing subset. To publish that subset explicitly, use the receipt from the operator's trusted state directory.

```sh
lit land batch-state/runs/BATCH/result.json --repo batch.git
```

`land` checks the retained tested ref, verifies ancestry, rereads queue membership and exact PR heads, and uses a lease on the original target SHA for one push. GitHub applies the repository's branch rules. The lease atomically guards the target ref. Use `propose` when a repository requires GitHub's own merge-queue transaction.

For a selection by label or review count, the binary rechecks the tested PRs. With `--prs`, every explicitly named PR in the receipt still has to meet the selection rules. GraphQL reads up to 25 of these PRs per request. REST reads a single PR by number and filters larger lists before requesting reviews. Merge-queue receipts still read the full queue.

To measure the time from a tested receipt to the push, run `python -m benchmarks.landing target/release/lit --open-prs 1000 --latency-ms 10`. The [benchmark](benchmarks/landing.py) uses a temporary Git remote and a local REST server with simulated latency. It excludes CI and time waiting in GitHub's merge queue.

## Take a change back out

Tests that take long can run after a change lands instead of before, if a change that breaks one goes back out by itself. When such a run fails, `lit backout find` gets the last commit whose run passed, the one that failed and a command that runs the failing tests.

```sh
lit backout find --good "$LAST_PASSED" --bad "$FAILED" --test "(npm ci || exit 127) && npm test -- billing.test.ts" --out found.json
lit backout open found.json --repository owner/repo --label lit-ready
```

A pull request that has merged the branch into itself can land as it is, without a merge of its own. The landing before it is then a second parent. Where that happens, give both commands `--tips` with the commits that the branch pointed at, so lit can tell where one landing ends and the next begins. On GitHub, `gh api --paginate "repos/owner/repo/activity?ref=main&per_page=100" --jq '.[].after'` lists them.

Use the same trusted list for both commands. Include the last passing commit, the failing commit and every branch tip in between. A page of recent activity may leave out a landing. If an interval spans several commits and lit cannot separate the pull requests, it stops instead of undoing the entire interval. Check the history manually if the tips are unavailable. The report records the commit immediately before the change as `before`. The job that opens the pull request reconstructs that boundary independently and checks it against the report.

Each test attempt runs in a fresh temporary clone, including retries. The source branch, index and local files stay in place. Commit tracked changes before starting. With `--workdir` set to a subdirectory, the command runs in that same subdirectory of each clone. Include dependency setup in the command because ignored files such as `node_modules` stay behind. Use exit 127 when setup fails so lit reports an error instead of blaming a change. The clones share Git objects with the source and provide no security boundary. Run tests on a disposable worker without credentials.

`find` runs the command on the failed commit again. A test that then passes was flaky, and nobody is blamed. Otherwise it halves the changes that landed in between, each pull request of a batch by itself, until one is left that fails while the commit before it passes. It also checks that the tests pass without that change. It exits 3 and says why when there is no change to take back: the tests also fail on the last good commit, later changes build on the culprit, or another change is broken too.

`open` puts the reversal of that one change on the branch's current tip and opens a pull request for it, which lands like any other. It comments on the pull request that broke the tests. A back-out is never backed out again, and closing its pull request is final: running `open` again opens no second one.

Run the two in separate jobs. `find` runs the code of the branch and needs no credentials. `open` needs a token that can push a branch and open a pull request, and runs none of that code: it takes from the report only which of the landed changes to reverse. As with every pull request that a workflow opens, its checks start only with a GitHub App's token.

## Batch ahead of GitHub's merge queue

This is for repositories that keep GitHub's merge queue. For one without it, see [Land pull requests](#land-pull-requests).

GitHub's merge queue tests a few groups at a time, so a repository that agents commit to all day lands far fewer PRs per hour than it receives. The batcher puts every ready PR into one batch PR, so one pass of the queue lands all of them.

A PR is ready when it carries the label (default `lit-ready`), comes from a branch in the same repository, has no unresolved review threads, and has passed the check that `--context` names on its current head. Every other check on it has to be over and green as well, whether the branch requires it or not. The log says what holds a PR up. Only people with triage access can add a label, and a PR from a fork is never batched. Right after the branch moves, GitHub briefly cannot say whether a PR can merge; before pinning or cutting a batch, lit reads a PR whose check passed again, 5 seconds apart and at most 6 times, instead of leaving it for the next batch. The label hands the PR to lit: if its native auto-merge is on and GitHub has not queued it yet, the batcher turns auto-merge off, says so in a comment on the PR, and batches it. Remove the label to merge a PR on its own: the next pass releases its pin, and a suspect whose pin is gone or moved leaves isolation, so the other suspects retry together. Each pass pins ready heads under `refs/heads/lit/ready/N`, builds one batch PR, enqueues it, and on a failure splits the batch to find the PR that broke it. Blame reads the failing tests' receipts from the batch's own merge-group runs, since the batch PR's status comes from the fast PR checks, so one red batch can name the PRs that broke it. Each failing test that only one member's changes could explain names that member, and every member named this way goes back in the same round. Members the receipts clear go back into the next multi-PR batch instead of being re-tested one by one, and only the members a failing test cannot tell apart are split further. A PR that fails alone, or that blame ejects, is recorded at `refs/heads/lit/rejected/N` at that head and skipped until it is pushed again. lit sends it back to its author in the same pass: one comment names the batch, the main commit it failed against, the failing check and the failing test files from the receipts, and the PR gets the `lit-returned` label, so an agent can watch for either. When the author pushes a new head, the next pass takes the PR back and removes the label. All state lives in refs under `refs/heads/lit/`, so a pass that stops anywhere is resumed by the next one.

```sh
lit intake OWNER/REPO --context "CI / tests" tick --label lit-ready
```

`--context` (the action's `context` input) names a commit status that one of your workflows posts. A job of GitHub Actions is not one, although GitHub lists both alike. With lit v0.1.30 or later, name a job as `job:tests`, or every job of a workflow as `workflow:CI`.

`tick` returns while GitHub checks a batch, and the next call carries on. Run it on a schedule and when the required check finishes. For a few seconds after each push to the branch GitHub does not say whether a PR can be merged (`UNKNOWN`). The binary then asks again for up to ten seconds before it leaves a ready PR out.

Before enabling the batcher, create a [GitHub environment](https://docs.github.com/en/actions/reference/workflows-and-actions/deployments-and-environments) named `lit-batcher`. Allow only the protected `main` branch and no tags. Store `LIT_APP_PRIVATE_KEY` only in that environment. Remove any repository copy and exclude this repository from access to any organization copy. A workflow on another branch can request a repository secret even if it never calls lit. Set `LIT_APP_CLIENT_ID` in the same environment. If your plan lacks these controls, keep the key in a trusted external coordinator.

Protect changes to the coordinator on `main`. Keep the job on a clean runner, pin both actions to reviewed commits and never run PR code or restore PR-controlled caches or artifacts here. The [workflow_run event](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#workflow_run) only wakes the coordinator. The token action defaults to the current repository. `permissions: {}` limits the built-in token separately from the App token.

```yaml
on:
  schedule: [{cron: "*/5 * * * *"}]
  workflow_run: {workflows: ["CI"], types: [completed]}
  workflow_dispatch:
permissions: {}
concurrency: {group: lit-batcher, cancel-in-progress: false}
jobs:
  batch:
    if: github.ref == 'refs/heads/main'
    environment:
      name: lit-batcher
      deployment: false
    runs-on: ubuntu-latest
    steps:
      - id: app
        uses: actions/create-github-app-token@f418cff399f7aef4c2f0ad47e25ca7a6abbdd6fc  # v3.4.0
        with:
          client-id: ${{ secrets.LIT_APP_CLIENT_ID }}
          private-key: ${{ secrets.LIT_APP_PRIVATE_KEY }}
      - uses: CakeRepository/lit/actions/batcher@6f666c8fb85639552c280b00048956894f12a2b2  # installs lit v0.1.44
        with:
          token: ${{ steps.app.outputs.token }}
          context: CI / tests  # a commit status; for a job of GitHub Actions see above
```

On GitHub.com, [`deployment: false`](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/control-deployments) keeps scheduled passes out of the deployment history. Omit it on hosts that lack this option or when using custom deployment protection rules. The branch restriction must be enforced in the environment settings. The job condition alone cannot protect the key from a different workflow.

When the pinned sources still need combined validation, the batcher opens their PR ready for checks. Repositories that validate on PR events should handle `opened` as well as `ready_for_review`. Converting a batch to draft pauses admission.

A batch lands once it has passed that check and GitHub would merge its PR. Another check that fails there, or still runs, stops the batch only if the branch requires it. Then lit splits the batch, and a PR that fails on its own goes back with the name of that check. So everything the branch requires has to be able to pass on the PR of a batch: a check of titles, for example, should leave out the branches that start with `codex/ci/lit-v1/`. When GitHub loses the run for a batch, or someone cancels it, nobody will ever say how it went. Once no run is left and nothing has happened for an hour, lit closes the batch and tests its PRs again. If that happens several times in a row, it waits two, four and then eight hours.

With many agents, more PRs pass alone and fail together, and one batch of everything spends most of its runs halving. `--max-batch N` (the action's `max-batch` input) caps a fresh batch at the N lowest-numbered ready PRs; the rest stay pinned for the next one. `--max-batch auto` sizes each batch from the recent share of PRs that came back red, using Hwang's binary splitting: about one in ten red gives batches of 8, one in a hundred gives 64, and it starts at 32. The counts live in the intake's own record under `refs/heads/lit/active/BRANCH`. When a failed batch leaves suspect groups to re-test, rounds alternate: a ready PR that has not failed goes before the next suspect group, so it waits behind at most one failed round, and the suspect groups keep their order. While a suspect round is still checking, lit can validate and land one independent singleton. It first tries a never-failed PR, then a member of a waiting split. A split member needs a passing check on its exact combined tree. The coordinator excludes branches that carry unmerged commits from another suspect or a previously rejected head. It preserves an old rejected head under `refs/heads/lit/prior-rejections/HEAD` when a re-push clears the original hold. Before cutting a fresh batch alongside the singleton, lit also sets aside PRs that share any of its unmerged commits. Independent PRs can still fill the batch. If all remaining suspects leave, lit waits for the singleton before collecting all ready PRs again. The active singleton is recorded under `refs/heads/lit/parallel/BRANCH` so a restarted coordinator can finish it. While the other lane's batch PR holds a merge-queue group, lit does not land directly on the branch, since that would restart the group's run; the batch goes through the queue or waits instead.

Every pass says what it decided. When it could cut a batch it prints `Batch plan: taking K of N ready PRs (why)`, where the reason names a limit only when it cut the batch (the `--max-batch` number, or for `auto` the limit and the recent red share it came from; one red PR among the last few finished moves `auto` from 32 to 4, and it takes a red share past a third to reach 1) and is left out when nothing was cut. While a batch is in flight the plan lists the PRs waiting outside both lanes. It names a PR checking independently in parallel and distinguishes it from a batch stacked behind the first. If lit cannot verify who occupies the other lane, it reports that the count is unavailable.

For batches created by `tick` in GitHub's merge queue mode, removing the ready label also withdraws a PR **while the batch is being checked**. The next `tick` with the same label releases its pin, closes the open batch and lets the remaining sources board again. This works in both lanes and records no test failure. If a page of labels cannot be read, the pass stops before changing pins. A removal can still race with a merge between passes. Check that the batch closed before merging a source separately.

Flights started by `ready N...` and older flights without a recorded label keep their pins. Use `withdraw N HEAD` for those. Run `tick` for label changes, as `drain` resumes from pins without polling labels.

Within one intake process, lit keeps the last two Git manifests keyed by the exact base and batch commits. This lets a tick check both lanes for withdrawn labels and then advance them without reconstructing either merge chain twice. Every lock still has to match its source list in order. This cache holds no review decisions, check results or ready refs.

A batch cut from one ready PR flies alone even when others are minutes from ready. `--boarding-window MINUTES` (the action's `boarding-window` input; off by default, a host opts in with `5`, at most 1440) makes a tick hold a lone ready PR while other labelled PRs are close to ready: blocked or unstable (not conflicting or behind), approved and without open threads, with a required check that started under an hour ago and is still running, on a head lit has not sent back. It waits at most the window counted from the lone PR's green time, never when nothing else is close (a failed or missing check is not close), and never for a batch limited to one PR or for a suspect group. A held pass prints `Batch plan: holding 1 of N ready PRs (...)`, and a `Boarding closed:` line when the window ends.

A PR waits twice: for its own checks, and then for those of a batch. `--early-boarding` on a tick (the action's `early-boarding: true`; off by default ahead of GitHub's queue, needs a lit release that has it) lets the two overlap. A labelled PR then boards while its required check still runs, under the same conditions as a PR that the boarding window counts as close. The batch lands, or enters the queue, only once that check has passed on every PR aboard. If one fails, lit withdraws the batch, and the others board again without that PR, so this suits a repository where few PRs fail their own checks, and it costs more runs. With `--direct-drift none` a lone PR that already holds the branch's tip gets no batch: its own check runs on the tree that would land.

The flight board is log lines only and on by default; `--no-flight-board` (the action's `flight-board` set to false, False, off or 0) turns it off. It adds departures-board lines (`Flight board [main] | flight ... | 3 aboard | in the air 412s`). Comments are opt-in: with `--flight-notes` (the action's `flight-notes: true`) each source gets one comment when its batch lands (how many other PRs flew with it, never their numbers, and its intake-to-landed time) and a returned PR's note opens with a kind "Go-around" line before the failing check and tests. The comment is posted after the landing is recorded, and a comment that cannot be posted never fails a landing. Batch PR titles and branch names do not change.

The merge queue tests a batch again after its PRs already passed, and in a busy repository that wait is most of the time from green to merged. `--direct-context CONTEXT` (the action's `direct-context` input) names a full-suite status set by the repository's own workflow, and skips the queue when checks that already ran cover the batch. Either the batch PR passed that status at its exact tip and the branch has not moved since the batch was built, so the tested tree is the tree that lands, or every PR passed it at its exact head, no two PRs change the same file, the branch has not changed any of those files since a PR was tested, and the batch changes nothing outside its PRs. lit then pushes the batch tip to the branch itself in the same atomic push that closes the batch, and GitHub marks each PR merged. A batch that misses these, or that the branch refuses, goes through the merge queue, and its record under `refs/heads/lit/active/BRANCH` says why. The App has to be on the branch ruleset's bypass list for the push to land.

If a direct intake push fails, lit reads the edited refs from the remote in one request. When the target, pins and active record all match the intended changes, lit continues from the remote state without submitting the same work again. Another process could have made those changes, so lit does not post landing comments for this observation. A confirmed remote rejection with all the old values intact still sends the work through the queue. If the read fails, the values disagree, or the old values remain without an explicit remote rejection, the pass stops. Check the remote and run intake again once it can report the current refs. A successful push incurs no extra read.

The file rule trusts that a change the branch made after a PR was tested cannot break it when the two touch different files, and that is not always so (a renamed function, a changed default). `--direct-drift none` (the action's `direct-drift: none`) drops that trust: a direct landing then takes one PR at a time, and only when the tree that lands is exactly the tree its full-suite status ran on, so every landed tree was tested as it is. Anything else is tested again as a batch. `--freshen` on a tick (the action's `freshen: true`) makes that the usual case: each labelled PR whose required check has not passed or failed yet, and whose head lacks the branch's tip, is brought up to date with the branch first (GitHub's update-branch, as the App), so its check runs on the tree that would land and the PR can land on the pass after it goes green. With `--direct-drift none`, where one PR lands directly per tip of the branch, it does so only for a PR that could land alone: no batch is in the air, and every other labelled PR is a draft, in conflict, sent back, failing its required check or not a PR against this branch from this repository. PRs that would share a batch are left behind, since the batch tests them on the branch anyway and an update would only start their checks over. A check that is already running on such an update is left to finish: lit restarts a running check once per pushed revision, and a PR that goes green behind the branch is tested again in a batch. A PR that is green, red, pinned or sent back, or that GitHub will not update (a conflict, a newer push), is left as it is. With `--direct-drift none`, a PR whose head already holds the branch's tip and passed the direct-landing status can land on its own. The branch fast-forwards to that exact head.

A direct landing starts over the batch in flight, because that batch was built on the old tip: one PR gains a round, and each other PR aboard loses one. So lit does it only if that throws away at most 20 PR-minutes, counted as the time the batch has flown times the other PRs aboard: 20 minutes of a batch with one other PR, about 3 minutes of a batch with seven. That is about what waiting for one more flight costs the PR that wanted to go alone. A PR that is alone aboard may always land. The wait ends when the batch lands, or as soon as a check fails that it has to pass. lit also looks at the jobs of the run that a commit status links to, so a failed job counts before that status says so. The PRs of the failed batch are then tested again in two parts instead of together. A check that is red on the waiting PR too, which passed, decides nothing. A batch counts as stuck rather than nearly done, and holds nobody, once none of its checks has begun or ended for an hour, or for twice as long as the longest one took on the waiting PR if that is more. The log names the batch a PR waits for.

To keep a stream of ready PRs from restarting the same work over and over, lit remembers which PR numbers and head commits lost their turn. If the next batch includes any of those exact revisions, nothing lands ahead of it, however little that would throw away, unless a check of it fails or it is stuck. The reservation survives a coordinator restart. The batch advances as soon as its checks allow, and normal withdrawal, failure and review handling continue throughout. A different revision of the same PR gets no reservation.

A batch holding a protected merge-queue group or isolating a suspect group keeps its existing protection regardless of age. If lit sees a group commit on the queued batch, it skips the search for a PR to land ahead of that batch for this pass. It checks again on the next pass.

GitHub can assign a group while lit checks a waiting PR. Before landing that PR ahead of the batch, the binary asks for current queue state in its final GraphQL lookup of the batch PR. If the lookup falls back to REST, lit reads the PR again by number. This catches a group assigned during the search. GitHub can still assign one between the last lookup and the push.

The binary asks whether GitHub has removed the batch from the merge queue when it reads the batch PR. If the check is pending or has no status yet and GitHub returns an empty removal history, lit saves one request while waiting. A completed check, a possible removal or an incomplete history still triggers a separate event lookup before admission or rejection. Source heads, pins and reviews are checked as before.

lit keeps refs/lit/have/ in its bare repository pointing at the commits it last fetched, so each later fetch downloads only what is new rather than the whole history. `--repo-dir` (the action's `cache-dir`) keeps that repository between passes too: on a persistent self-hosted runner, a folder beside the workspace in the runner's work folder makes a pass fetch only the commits pushed since the last one, and the action keeps its verified release there too, checking it against the pinned checksum before each use instead of downloading it again. The action's guard hands that folder back to the runner's user after each pass, and one batcher job should use it at a time.

To see where a pass spends its time, set `LIT_TRACE=1` in the job's environment. lit then prints how long each GitHub request and Git command took, and the whole run, to stderr. Only the request path and the Git subcommand are printed, never a query string, token or URL.

With `--stack-depth 1` (the action's `stack-depth` input; `auto` stacks only while the flight in the air is at most 25% likely to go red, `1-(1-p)^n` for the recent red share `p` and `n` sources aboard, with the red counts kept between batches; `plan` only logs what 1 would have stacked; the default 0 keeps one flight at a time), once GitHub assigns a protected group commit to a healthy batch, the next intake pass prepares one more wrapper from newly ready sources, so a PR that turns green while a batch is in the air boards at once instead of waiting for it to land. Each wrapper is built on the branch alone, so it validates its own tree; the merge queue validates the stack. A red predecessor leaves the queue and the queue rebuilds the successor's group without it. With the flight board on, the log says which flight each source is on and what it lands with. Its checks can run while the first batch is still in the queue. Lit submits the successor behind the same predecessor PR and head, after previewing the combined Git tree. GitHub validates the resulting merge group. Two simultaneous protected builds require queue build concurrency of at least two and available CI workers. The host's merge-group completion check must look only at the group's own entry, or skip wrappers already reachable from the branch: a check that re-verifies the sources of every wrapper between the branch and the group head fails a successor whose predecessor landed first, because the predecessor's sources are closed by then.

Use a GitHub App token: branches and PRs created with the workflow's own `GITHUB_TOKEN` start no checks. The App needs read and write access to contents, pull requests and workflows, and read access to actions, checks, commit statuses and issues. The other intake actions are `ready N...` to pin named PRs, `drain [--no-wait]` to resume, `withdraw N HEAD` to take a pin back, and `report N` to count the workflow runs a landed batch used.

## Follow a merge through release

Run `lit delivery` with the GitHub Actions job that actually delivers the change. Choose a separate job for each destination. For example, a successful lab run can skip the production job entirely.

```sh
lit delivery owner/repo --pr 123 --workflow release.yml \
  --job "Deploy production" --environment production --artifact deployment-evidence
```

The native command reads the PR's merge timestamp and commit, then looks for that commit on the PR's base branch in the same repository. It considers push, scheduled and manually dispatched workflows. It requires success for both the run and one uniquely named job in the run's latest attempt. It reports the earliest matching job completion among those attempts. Compare `merge_to_run_seconds`, `run_to_job_seconds` and `job_seconds` to see where time went. The middle interval includes earlier jobs and any waiting time.

When you rerun only failed jobs, GitHub can list earlier jobs under new IDs in the latest attempt. Lit checks job times against the run's `run_started_at`. A job that finished before the restart cannot satisfy a delivery, verification, preparation or gate requirement. For example, if the first attempt deployed a service and the retry only verified it, the two jobs cannot establish a deployment and verification in one attempt.

The timeline keeps elapsed time from the original run creation. It includes earlier attempts in `before_first_job_seconds` and counts work and gaps only from the first job that ran in the current attempt. A span crossing the restart or a missing retry start gives an incomplete-data error. On a first attempt without a start field, Lit uses run creation for job timing.

A successful job can skip a conditional deployment step. To check a specific sequence, add `--step "Verify bundle" --step "Apply release"`. Each name must occur exactly once in that job and have a completed, successful result. Lit checks increasing step numbers and non-overlapping timestamps within the job. Other steps may intervene or be skipped. This uses the existing job listing.

With `--step`, the report includes `required_steps` and the matching names, numbers and times under `first_observed.steps`. A missing, ambiguous, unsuccessful or out-of-order step disqualifies that run. Look for the first mismatch in `unconfirmed_runs`. An absent steps array, duplicate step numbers or inconsistent times for required steps are data errors. A step can report success without changing the target. Keep independent evidence of the deployment.

If one destination needs several jobs, require them together. Two separate queries can find successes in different releases.

```sh
lit delivery owner/repo --pr 123 --workflow release.yml --source-clock \
  --job "Deploy lab web" --step "Check health" \
  --verify-job "Deploy lab API" --verify-step "Deploy lab API=Check health"
```

Repeat `--verify-job` for each additional job and `--verify-step JOB=STEP` in order within each job. Additional job names must be distinct from the primary job, each other and the preparation and gate jobs. They cannot contain `=`. Each must succeed exactly once on the same SHA in the same run attempt. Lit uses the existing jobs listing. It picks the attempt whose **last required job** finished earliest, breaking ties by run ID. Missing or skipped jobs or required steps leave that attempt unconfirmed.

Read `first_observed.all_jobs.completed_at`, `merge_to_completion_seconds` and `after_primary_seconds` for the full set. This object also includes `additional_jobs` with job IDs and step evidence, `earliest_to_completion_seconds` and (when available) `open_to_completion_seconds` with `--source-clock`, and `trusted_green_to_completion_seconds` with `--context`. The ordinary timings, timeline, `--step`, artifact and environment checks still describe the primary job. Keep separate observations for separate destinations. Job metadata alone cannot prove external health.

- Add `--source-clock` to estimate time from the earliest Git committer date among all commits on the PR. Use the source PR to measure a particular change. A batch includes all its branches. Under `source_clock`, `earliest_commits` lists every SHA tied for that date. Compare `earliest_to_head_seconds` with `earliest_to_job_completion_seconds` to see how much time a clock starting at the final head would omit. The latter stays null without a qualifying observation. The estimate includes later commits, branch updates and waits.
- When GitHub supplies the PR creation time, `source_clock.pull_request` shows `opened_at`, `open_to_merge_seconds` and `open_to_job_completion_seconds`. The last field stays null until all requested evidence passes. This window includes draft time and survives force pushes on the same PR. If a PR opened two hours before the oldest remaining commit date, `seconds_before_earliest_commit` reports 7200. It is zero when the visible history reaches back to or before opening. A gap can also reflect clock skew or a change of scope.
- This option reads the [PR commits listing](https://docs.github.com/en/rest/pulls/pulls#list-commits-on-a-pull-request) and needs 1 to 250 commits connected to the exact PR head. Lit rejects incomplete, duplicate, cyclic or disconnected histories, parents dated after their children, and a head dated after merge or requested trusted green. Git dates are editable. A rebase can erase earlier attempts and imported history can predate the work. Keep the original workstation timestamp separately when measuring a deployment target.
- Add `--context "Trusted PR Validation"` with your exact commit status name and read access to statuses to measure from green. Lit uses the original PR head and the same clock as intake. It counts consecutive successes by `github-actions[bot]` linked to this repository's Actions runs, ending at merge. A retry after merge cannot shorten the clock. A pending, failed or untrusted status breaks the streak. Missing green at merge yields `unconfirmed`. This is a historical status check and cannot establish which workflow posted the status.
- Compare `trusted_green_to_merge_seconds` and `trusted_green_to_job_completion_seconds` against the three post-merge intervals. A missing delivery leaves the total null even when the merge interval is known.
- Add `--timeline` to see how much of `run_to_job_seconds` had jobs running. Lit reuses the attempt's job listing. Under `first_observed.timeline`, `before_first_job_seconds` runs from workflow creation to the first positive job span or delivery start, whichever comes first. It can include previous attempts. After that, `gap_seconds`, `single_job_seconds` and `parallel_seconds` count wall time with zero, one or multiple jobs running until delivery starts. Each instant counts once. Durations round down to whole seconds after aggregation.
- `longest_gap_started_at` and `longest_gap_seconds` locate the earliest longest gap after work began, including any final wait for deployment. With no gap they are null and zero. Lit ignores skipped jobs, counts other completed jobs regardless of outcome and requires consistent job identities and timestamps. A gap alone cannot distinguish approvals, scheduling and other causes. Overlap can include unrelated work.
- To measure work done while a check runs, add `--prepare-job "Build candidate" --gate-job "Validate lab"` to the delivery command. Use exact job names, including any reusable workflow prefix. Both jobs must succeed exactly once on the same SHA and attempt before delivery starts. Under `first_observed.preparation`, `overlap_seconds` counts time spent running simultaneously. `gate_to_ready_seconds` measures how long preparation held up readiness after validation. `ready_to_job_start_seconds` includes all intervening work and waits. Timestamps alone cannot prove a dependency, artifact identity or a speedup.
- Use `--environment` for a GitHub Actions deployment. The environment and SHA must match and a success status must link to the exact job. The time from deployment creation to job start can include scheduling and approvals.
- Use `--artifact` for a named release record, such as a specific channel manifest. The artifact must be unexpired, unique in the run and created during the job. GitHub's artifact metadata identifies the run, so a concurrent job could also have created it.
- If a later release combined changes, pass its explicit `--run ID`. Lit checks Git ancestry and labels the relationship `descendant`. A later revert can leave the original commit in history.

The JSON is historical evidence about the configured workflow. It cannot prove a customer installed a release or authorize a promotion. Read access to pull requests, Actions and repository contents is sufficient. Environment matching also needs read access to deployments. Lit makes only GET requests and reads no logs. Only `--source-receipt` reads artifact contents.

### When a workflow ships an earlier commit

A workflow running on today's main can deploy yesterday's build. By default `release_sha` describes the workflow head, so a PR merged today could appear in that observation. To check the selected revision, have a trusted release workflow record its resolved source in an Actions artifact. Pass the exact run ID and artifact name.

```sh
lit delivery owner/repo --pr 123 --workflow release.yml --run 700 \
  --job "Deploy staging" --source-receipt selected-source-700-2
```

The ZIP must contain one top-level UTF-8 JSON file. A version 1 record looks like this.

```json
{
  "schemaVersion": 1,
  "runId": "700",
  "runAttempt": "2",
  "ref": "refs/heads/main",
  "sourceSha": "0123456789abcdef0123456789abcdef01234567"
}
```

Use the full lowercase commit ID selected by the build. The run ID and attempt can also be positive JSON integers. If present, `releaseSha` must equal `sourceSha`. Lit checks the artifact's run, branch and workflow head, creation during the latest attempt by the end of the delivery job, size and SHA-256 digest. It reads up to 256 KiB of ZIP and 64 KiB of JSON in memory. The independent `--artifact` condition still requires creation during the job itself.

The selected revision must contain the PR merge and be in the workflow head's history. Either endpoint can match exactly. With this option, `first_observed.release_sha` and `relationship` describe the selected source. `workflow_sha` identifies the workflow and `source_receipt` records the artifact ID, digest and creation time. Jobs and environment records still have to match the workflow. A digest binds the bytes to the uploaded artifact. The workflow is responsible for recording the actual build input and verifying the deployed output.

Exit 0 means `observed`. Exit 1 means `unconfirmed` and includes reasons for nonmatching runs. Exit 2 means invalid input or an API or data error. A changing or incomplete listing, including a search over 1,000 results, fails the report. Recheck after the release finishes if the job is still pending.

## Record what a test job consumed

`trace` runs one job under `strace` in a fresh detached checkout and writes a footprint. Every path the job opened, executed, inspected or listed before it wrote that path counts as an input. Checkout inputs are recorded as the traced commit's Git entries: file modes and blob IDs, directory listings, and paths the job looked for and did not find. Files read outside the checkout are hashed, and environment variables are recorded as hashes. Reads of the checkout's own `.git` mark the job as revision-specific, and network connections are listed.

```sh
lit trace --repo batch.git --commit TESTED_SHA --out portal.footprint.json --test ./run-portal-tests
lit reuse portal.footprint.json --repo batch.git --candidate NEXT_SHA [NEXT_SHA ...]
```

`reuse` compares each candidate's tree with the footprint and prints `reusable` with the expected exit code, or `run` with the inputs that differ. It executes nothing unless you ask. Add `--environment` to compare the current environment and `--host` to compare the toolchain files on this machine. Add `--verify` to run the job on each candidate as well and report whether the prediction matched the actual exit code. Use `--ignore-env PATTERN` at trace time for variables that legitimately change per run, such as a run ID, and only after confirming the job does not read them.

A footprint is an observation of one execution under Linux `strace`. It does not confine the job, and a later run can read data the earlier one did not. A prediction alone cannot authorize a protected GitHub status; the required checks still run.

### When an environment exclusion changes

`cached-run`, `cached-units` and `dotnet-units` accept a finite `--audit-rate` from 0 to 1 inclusive. For example, `0.02` samples 2% of eligible passes. A malformed rate such as `NaN` stops the command before it runs tests or reuses a pass. A zero rate still respects the minimum sample required by an audit book. Preserving .NET audits requires a positive rate.

`cached-run` and `cached-units` check that today's settings still permit every environment pattern the earlier run ignored. Removing an `--ignore-env` pattern or switching to `--strict-env` can require another run. Even if a variable is absent today, it could have been set when the test passed. The same check applies to units from a proof store. Unit plans report `environment_policy` for an incompatible local record.

Pattern order and duplicates do not matter. LIT requires the original pattern or an explicit `*` covering every name. Replacing a pattern with a different glob can cause a conservative rerun. An ordinary passing trace under the new settings restores reuse without clearing the store. Keep the same or newer LIT version on all readers. Older versions can still accept the old record.

### When a job disproves a cached pass

If a shadow run or an enforce audit fails after `cached-run` predicted success, LIT retires every earlier pass for that job and argument list. Falling back to an older matching pass could repeat the same mistake. The next use must run the command. A fresh complete pass can establish reuse again. A failure on changed inputs that did not match a prediction leaves the other passes alone.

LIT keeps one counter under `<store>/<job>/invalidations/` per disproved command. Each contradiction appends one byte. A pass belongs to the count observed before the job started, so a concurrent pass that finishes late cannot reinstate an earlier result. Existing records start at zero. Keep the counters and footprints together on a trusted local filesystem with atomic append. Use one compatible LIT version across the store and start a fresh store on downgrade or partial restore. Older versions ignore counters.

An audit failure still needs investigation. Check for missing inputs, ignored environment variables and dependence on shared state. This rule applies to whole jobs under `cached-run` and its composite action. Individual unit stores and signed proofs have separate rules.

### .NET module initializers

A module initializer can set a switch before any test method runs. The runtime calls the initializer. In `dotnet-units`, every class now includes the startup code of each mapped project assembly, including the order of calls and the helpers they reach. If project types share a name and a module has an initializer, LIT uses the project assembly bytes because it cannot reliably distinguish the helpers.

Existing .NET class records need one fresh pass. Even when the current build has no initializer, an older record cannot show whether one was removed. Run the usual trusted refresh or sweep to rebuild those records. Other stores are unaffected.

### Tests that read .NET assembly metadata

An SDK build can change the Git revision in `AssemblyInformationalVersionAttribute` while leaving method bodies unchanged. In `dotnet-units`, a class that reaches a recognized assembly metadata read depends on the bytes of every project assembly in the map. The target assembly can be chosen at runtime. This includes calls through helpers, assembly and module attribute APIs, assembly names, module version IDs and file version information. Dynamic type lookups also count these bytes when the mapped program contains a reader.

A test can also read an assembly version through a type name. For example, `typeof(List<Widget>).FullName` includes the assembly identity of `Widget`. Methods that call `Type.AssemblyQualifiedName` or `Type.FullName` depend on the names of project types and the identities of the assemblies that define them. Moving a type or changing an assembly version can rerun those tests. A new informational version alone leaves this dependency unchanged. The full assembly checks above still apply whenever a test also reads that metadata.

The first validation after upgrading reruns affected classes with older keys. Other classes retain their existing keys. A rebuild can cause extra tests if the compiler changes unrelated bytes in an assembly. Keep all readers up to date. The map follows calls in your own assemblies and cannot infer every read hidden inside a third-party library or an external process. Run a full sweep when that distinction matters.

### Interrupted .NET test runs

In `dotnet-units`, a `refresh` withdraws the old passes for selected classes, including audits, before starting the first test. A `sweep` does this for every class. Each checkpoint restores only completed passes alongside the untouched classes. If the job stops after a failure, the next `enforce` runs the failed class and any other selected class without a saved pass. This can repeat some work after an interruption.

Use a single writer per job in a trusted store with atomic file replacement. Keep the latest `dotnet-record.json` when resuming. Restoring an older snapshot can restore a withdrawn pass. The read-only `enforce` and `plan` modes leave the store's class records unchanged.

Parallel .NET tests can interleave file operations. LIT pairs split strace lines by thread and syscall before recording the path and result. A missing or empty trace, an unmatched resumption or a call left unfinished cannot certify a passing class. If a worker exits during a call and strace reports an unknown result (`= ?`), LIT retains the possible file read or absence. Version 3 records replace older .NET records, which could omit those inputs. Validation runs every class until a trusted refresh or sweep rebuilds the records. Other test stores are unaffected. When preserving audit samples across a refresh, use version 3 snapshots on both sides.

### Keep .NET audits when a newer record arrives

A refresh can change which classes a commit samples. For example, adding one reusable class at the start of the list shifts every later random draw by one position. To use updated records while keeping both sets of audits, keep a byte-for-byte copy of the previous job's `dotnet-record.json` outside the checkout. After a trusted refresh, point `--store` at the current store and pass the previous file separately.

```sh
lit dotnet-units --mode enforce --store "$current" --job agent-tests \
  --tests-dll out/Tests.dll --run 'dotnet test out/Tests.dll {filter}' \
  --audit-rate 0.02 --preserve-audits-from "$previous/agent-tests/dotnet-record.json" \
  --receipt selection.json
```

LIT evaluates both records on the same build, commit and inputs at the specified rate. It runs all classes required by the current store plus every class either sample picked. A failed or missing class stays mandatory even if its older record passed. Each newly reusable class must have a passing entry from the current record's commit. The receipt's `audit_handoff` lists those classes, the producer commit, both file hashes and both complete samples. `audited` counts distinct rechecked classes that would otherwise have been reused.

Only a final `refresh` or `sweep` write with a previous record includes the job and SHA-256 of its input. Partial checkpoints have no link. The option requires a matching direct predecessor and an audit rate above zero and at most one. Missing or mismatched evidence stops the command. If no update arrived, use the original store normally. A digest links the files but cannot authenticate the writer or prove freshness. Use independently trusted snapshots, keep the build fixed, and never take a store from the code being tested.

### One footprint per test file

A large suite rarely reuses as a whole, because almost every change touches something one of its files reads. `trace-units` keeps a footprint for each test file instead, and `select` lists the files a candidate must run.

```sh
lit trace-units --workdir . --cwd web --units-file test-files.txt \
  --each 'bun test --timeout=15000 ./{}' --out units.json
lit select units.json --workdir . --discover 'web/*.test.*' --strip web/ \
  --host --list to-run.txt
```

With `--each`, every unit runs as its own command under its own trace, one after another. Alternatively, `--pattern REGEX --test COMMAND` traces one command and starts a unit at each process whose argument list matches the pattern, so any runner that starts one process per file works unchanged. A unit runs when it failed when recorded, when any input it read differs, or when a file matched by `--discover` has no footprint. Files that an earlier unit of the same recording wrote, such as bytecode or transpiler caches, are listed as shared state and are not treated as inputs. Running a selected subset still breaks any test that depends on what another file did first.

### When the same test fails in several jobs

Give `lit blame` all the failing jobs' receipts for the same combined tree. Two jobs can run the same test file against different inputs. If one execution could see only change A and another could see only change B, lit names both changes. A failure explained by neither change still calls for a check on the base. Intake uses the same evidence and falls back to splitting the batch when a failure is unexplained.

Receipt order and repeated copies do not affect the decision. In the `--out` report, `suspects` lists all changes visible to each test. When executions of a test have different sets of suspects, `observations` also shows those sets separately, including an empty list for an unexplained failure. The receipt format and the names used for reruns stay the same.

### Changing the unit command

`cached-units` checks the checkout-relative `--cwd` and the argument list that `--each` expands to for each file. Changing the executable, a test selector, an argument boundary or the working directory invalidates a previous pass even when the job name and source files stay the same. Shell quoting that produces identical arguments keeps the record eligible. An `invocation` miss reports no argument values. The same comparison applies to every `--proof-store`.

When `{lcov}` generates coverage arguments, Lit records the positions of its temporary output directories in `lcov_slots`. Only these generated arguments may vary. Literal coverage flags still have to match. Existing plain records with matching commands and working directories remain usable. Older coverage records without slot information need a fresh trace. Refresh signed imports with the updated `proof take` before using them for quorum decisions.

Keep `--batch` equivalent to running the selected `--each` commands. Batch results do not write unit records. Changing only the batch command cannot change the meaning of a stored single-file pass. Use distinct jobs when a runner changes behavior outside the recorded arguments and inputs.

If a traced shadow run or audit fails a unit that LIT predicted would pass, the next plan reports `disproved` for that job and unit. Other units keep their evidence. A passing batch alone cannot restore reuse. Run `--each` without `--batch` or refresh in shadow mode to record a complete passing trace. Only a trace planned after the failure can restore local reuse and proof export. A late pass from an older run cannot overwrite that recovery.

The local store keeps a counter under `invalidations/units/` and a separate record for each recovered generation. Supplemental proofs cannot establish that they observed this store's failure, so that name continues to require local evidence even after recovery. The counter does not revoke proofs already published to other stores. Keep counters and records together in a trusted store. Avoid partial restores, rollbacks and sharing a store with older readers. If a write fails, discard the affected cache before relying on it again.

For a single `bun test` invocation, add `--batch-report bun`. Bun can print a summary after stopping early. LIT compares the reported file total with the files sent to that process after reuse and sharding. On failure it traces only named failures if one final summary matches, every requested path fits the log format and the failure names belong to the batch. Otherwise it traces the whole batch, including when a path contains spaces. A zero exit with a conflicting file count or multiple summaries stops the job before LIT writes a passing receipt.

On GitHub Actions, when Bun prints a group for every test file, use `--batch-report bun-github`. A process can exit zero halfway through a batch. This mode checks for one closed group per file in the sorted order sent to Bun, a zero failure count and a final summary matching the file and test totals. An incomplete successful report exits 2 without writing a receipt. On a failed run, missing or mismatched groups force the full traced retry. Use `bun` for runners without Actions groups.

The original `bun` mode still accepts a silent zero exit. Neither mode creates individual passing records from a successful batch or verifies individual assertions or test filters. Keep the invocation and logs under trusted control. A process that controls its output can imitate the report.

### Running first what a change could break

A test can break in a file that the change never opens. When a pull request changes a message, the test that expects the old words may live somewhere else. `cached-units --mode plan --affected-by <rev>` names the units that the changes from that commit to `HEAD` could reach, from what each unit read when it last passed:

```sh
lit cached-units --store "$records" --job suite --each 'bun test {}' --units-file tests.txt \
  --mode plan --affected-by "$(git merge-base origin/main HEAD)" \
  --log /dev/null --receipt plan.json --list affected.txt
```

`affected.txt` then lists only those units, and `affected` in the receipt says why for each one. A changed file counts for a unit that read it. With `--symbols` it counts only if a function the unit ran is different. A unit with no usable record always counts, so new tests run too. Records may be older than the commit you name. What the branch changed in between makes no unit affected.

Use the list as an early warning, before a pull request joins a batch. It says nothing about the units it leaves out, so keep the full or enforced run that decides whether the change lands.

### Sharing a cache across test workers

Use `cached-units --shard 1/2` and `--shard 2/2` to split one job. Give all workers the same commit, job, mode, test set, pin list and shard count. Keep the store protected from the test commands. A worker can finish before another starts. For example, if the first worker passes A and C, their new cache entries must leave B and D with the second worker.

The first worker publishes a complete assignment under `<store>/<job>/shards/` before running tests. It balances the required files by recorded seconds and gives every other file an owner in case it needs to run later. Units in `--pin-file` stay together on worker 1. Each owner checks reuse and audits against its own inputs. A sharded run reserves one audit draw per distinct unit in name order, so a new cache hit cannot shift another test's draw.

Run every shard with the same LIT version and a shared store that supports atomic publication. For separate machines, start from identical cache snapshots and inputs. Give each worker fresh log and receipt paths for this run. Require one successful receipt for each worker and matching `shard_plan` values. This digest identifies the assignment. It cannot establish that a test passed.

For a coverage check, sum `ran + shard_reused` across all workers and compare with the number of distinct tests discovered. Each worker counts reuse only for the tests it owns in `shard_reused`. The existing `reused` field describes the worker's view of the whole suite and can include records another worker just wrote.

For retries, use the `failed` array in the `cached-units --receipt` file. It contains every unit that failed after tracing, including failures beyond the first 200. The CLI summary counts all failures. The historical `ledger.jsonl` samples at most 200 failed names per entry. Never use that sample as a retry list.

Each `cached-units` receipt estimates the work behind all `predicted_reusable` units, including those selected for audit. In plan mode, enforce mode and sharded shadow runs, `seconds_predicted_reusable` sums their previously recorded durations. A single-worker shadow run uses the current measurements when available because it runs the whole suite. Read this estimate once per suite view. Summing it across workers would count the same units repeatedly. Use `seconds_ran` for work performed on one worker and job timestamps for elapsed time.

Repeated runs with the same assignment inputs keep the original split, even when durations change. A new commit gets a new plan. A damaged plan stops the run. Keep plans in place while workers are active. To recover or rebalance, start all workers together with a fresh store or clear the job's `shards/` directory while idle. Single-worker runs and `--mode plan` do not publish assignments.

#### Splitting a suite across independent stores

Two machines can both run a valid local plan and jointly miss a test. For example, if the first machine falls back to a plain runner while the second balances work by its own cached times, each can assign the same test to the other.

For `shadow` or `enforce`, give every machine the same complete unit list and a fixed JSON assignment. Generate the assignment from the same inputs and algorithm as the fallback runner, before consulting any local records. For example, with `a.sh`, `b.sh`, `c.sh` in `suite.txt` (one per line), `groups.json` could contain `[["c.sh"], ["a.sh", "b.sh"]]`.

```sh
# Run both workers on each machine. They share a local store.
lit cached-units --store "$store" --job suite --mode enforce --each 'sh {}' \
  --units-file suite.txt --partition-file groups.json --partition "$machine/2" \
  --shard "$worker/2" --receipt "$out/$machine-$worker.json"
```

`--partition I/N` checks that there are N lists and each distinct unit appears exactly once. Only list I reaches the local planner. `--shard` balances work within that list and pins refer to its first worker. Audit draws keep their positions in the sorted full suite, including misses and units owned elsewhere. A host with no units can have an empty list. A batch command must include `{}`.

A local receipt reports `units` for this machine, `population` for the suite, `partition` and the assignment digest `partition_plan`. A valid file on each machine alone cannot establish agreement. Supply one immutable assignment, require every machine to succeed, and use its exact list for any fallback. When collecting receipts, compare the assignment digests and check every partition separately with its local unit list. `check-shards` verifies one shared-store group at a time.

#### Checking one attempt across workers

Two attempts can share an assignment even if different workers fail each time. Collecting just the successful receipt from each attempt can give the right total while neither attempt passed. To catch this, have the coordinator choose a fresh public `--shard-run` ID **before** launching the workers. Give every worker that ID and use a new one on every retry. Keep the expected commit, complete unit list, pin list and receipts outside the test commands' write access.

In this example `$suite` is a coordinator-supplied file with one distinct test path per line. The workers can run in parallel. Always require their exit statuses as well as the receipt check.

```sh
set -e
attempt=$(python3 -c 'import uuid; print(uuid.uuid4())')
commit=$(git rev-parse HEAD)
out=$(mktemp -d)
for worker in 1 2; do
  lit cached-units --store "$store" --job suite --each 'sh {}' --units-file "$suite" \
    --mode enforce --shard "$worker/2" --shard-run "$attempt" \
    --receipt "$out/$worker.json" --log "$out/$worker.log"
done
lit check-shards --job suite --commit "$commit" --mode enforce --shards 2 \
  --shard-run "$attempt" --units-file "$suite" "$out/1.json" "$out/2.json"
```

Pass the same `--pin-file` to both commands if used. The ID starts with an ASCII letter or digit and can contain letters, digits, dots, underscores, colons and hyphens, up to 128 characters. Use a separate ID per job attempt. A commit or branch alone repeats on retries.

With `--shard-run`, each receipt records the attempt, the names dispatched to the test runner (`shard_executed`) and those reused by this worker (`shard_skipped`). `check-shards` rebuilds the assignment from those names and the coordinator's inputs without opening a worker's cache. It requires a nonempty suite, every worker including idle ones, the expected attempt, successful final verdicts and exactly one owner per test. A missing or legacy receipt, a changed assignment or a failed check exits nonzero. On success it prints the combined run and reuse counts.

If you need to diagnose a failed run, add `--report-failures`. A passing attempt still exits 0. A complete attempt with test failures exits 1 and prints the summary with `exit_code: 1`, `failed` and `unsound` (failures predicted reusable). Missing or inconsistent evidence exits 2 without a report. Without this option both kinds of failure exit 2.

Only consider a retry after checking that each worker's own process status matches its receipt. One test failure cannot explain a different worker's crash. A failure report never establishes a pass. Keep the original report and record any retry separately.

This checks consistency among trusted receipts. A run ID is public. It cannot authenticate the workers or distinguish retries given the same ID. The runner must actually execute its arguments. Keep normal CI status, audit, artifact provenance and review requirements in place.

### Signed results from other machines

A machine that ran a job's files with `cached-units` can hand its passing records to CI, so the merge runs only what those records do not cover. Each proof holds the records written for one commit, the repository, the tree and the container image, and is signed with `ssh-keygen`:

```sh
lit proof pack --store /var/lib/lit --job unit --repository OWNER/REPO --image "$IMAGE" --out proof.json.gz
lit proof sign proof.json.gz --key ~/.ssh/lit_proof.pub   # an ssh-agent or hardware key works
lit proof push proof.json.gz --remote https://github.com/OWNER/REPO.git
```

The proof is pushed as `refs/heads/lit/proof/<commit>/<id>`. CI takes every proof for the commits it is about to merge and gives the result to `cached-units --proof-store`:

```sh
lit proof take --remote https://github.com/OWNER/REPO.git --repo . --repository OWNER/REPO \
  --commit "$PR_HEAD" --signers-at origin/main --image "$IMAGE" --into /tmp/proofs
```

A proof counts only when an allowed signer in `.lit/allowed_signers` signed it, read from the target branch so a change cannot add the key that vouches for it. It must also be for this repository, one of the given commits and the given image, and no older than `--max-age-hours` (72 by default). `--revoked` names key fingerprints to refuse. Anything else is skipped and those files run as usual. A signature says which machine made a claim, not that the claim is true: keep signing keys on machines that run tests in the same pinned image as CI, under an account the code under test cannot use, and keep an `--audit-rate` so CI still reruns a share of what proofs cover.

Trust is earned rather than granted by the key. Two things make one machine's word count for less until it has a record:

- **Agreement** requires `take --quorum 2` to find at least two different signers reporting the same invocation, the same repository inputs with the same contents, the same directories listed, the same missing files and a pass. Timing and the machine itself are left out of the comparison. Conflicting groups that each reach quorum leave the file to run.
- **Audits** use the highest of `--audit-rate` and the shares for a file's signers when you run `cached-units --audit-book book.json`. A new signer's share is 100%. Every 20 clean audits halve it, down to 5%. Lit updates each signer once per invocation. If any of that signer's audited files fails, Lit counts every failure and resets the share to 100%. Passes in the same invocation still appear in the receipt. Only later clean runs rebuild the streak. `take --audit-book` skips proofs made before the reset.

For each directory a test listed, `cached-units` records a digest in the unit and the ordered child names in the bundle. Verification checks that the names reproduce the digest before admitting the proof. Agreement compares the child names for each observed directory, including when an older record lists the directory paths as an array. A change to the listing can still require the test to run on the receiving machine.

With `cached-units --symbols`, a covered line can belong to several functions. For example, `function check(ok) { if (ok) return 1` can finish before any interior line runs. LIT keeps every function whose span includes a hit, including its first and last lines. A function with no instrumented lines also stays a dependency. A report with an unfinished record or invalid line count leaves the whole-file check in place.

An unchanged call can start calling a different function. For example, adding a local `rate` inside `total` changes which function an existing `rate(8)` calls. A test can also inspect the module's exports without calling any function. LIT therefore records a dependency on the parser's complete set of symbol paths and export names for each covered file. A change to either set requires a rerun. A file with unresolved wildcard exports keeps the whole-file check. A body-only edit to an unobserved function can still allow reuse.

New records identify these rules with `symbol_coverage: bindings-v2` on each test. Older records, including `inclusive-v1`, still work for unchanged files. After a file changes, its older records need a passing trace before function-level reuse resumes. For shared proofs, update writers, importers and readers together. A mixture of coverage formats requires the whole-file check.

Two passing executions can read the same file and exercise different functions. For each agreed test, `proof take` keeps the functions observed by **any** contributing record on a path covered by **every** record. If one run used `left` and another used `right`, changing either function requires a rerun. Editing a third, unused function can still allow reuse. Missing coverage or a missing table leaves the whole-file check in place for that path. Conflicting tables for the same blob in a job disable function-level reuse for that blob. These rules apply to the imported store. The original signed archives stay unchanged.

When several units use function tables from the same signed job, `proof take` writes that collection once, at the last selected unit from that job. Each file still needs its own agreement. A job with no selected units contributes no tables.

Use a dedicated `--into` directory. Each `proof take` publishes the complete set of eligible records for that invocation. Repeat `--commit` in one command to include several commits. If the quorum increases or a signer loses eligibility, old files may remain on disk but stop counting, even if the new set is empty. Finish the import successfully before using the store. Use separate directories for concurrent imports.

The store's `@lit-proof-store.json` lists current jobs and the SHA-256 of each canonical `proof-signers.json`. Publication starts with an empty set so an interrupted write cannot publish a partial import. A missing or mismatched signer index makes that job ineligible. The index checks consistency and does not authenticate the store itself. Keep the directory outside the test job's write access. Ordinary caches without either index still work, and older proof stores use their existing signer lists. Refresh an older proof store before reuse and use a reader that understands the new index.

CI keeps the book at `refs/heads/lit/audits`, fetched before the run and pushed after it. The push fails rather than overwrite a newer book:

```sh
lit proof book-pull book.json --remote https://github.com/OWNER/REPO.git
lit proof take ... --quorum 2 --audit-book book.json --into /tmp/proofs
lit cached-units ... --proof-store /tmp/proofs --audit-book book.json
lit proof book-push book.json --remote https://github.com/OWNER/REPO.git
```

Run the jobs that write the book in one concurrency group, and let only CI's token push `refs/heads/lit/audits` (a ruleset can do that), because whoever can write the book can clear a signer's record.

## Predict a landing

On a queue pass, lit checks the first multi-PR entry's assigned group commit. A completed failure
from a GitHub Actions check that GitHub marks required for the PR starts a split even while other
jobs run. A published failed-read receipt from that exact group can identify the source.
Otherwise both halves keep their pins. A running retry, an optional check or a replaced group
cannot identify a failed source. A singleton still needs the normal protected verdict.
For a workflow with one required aggregate status, its publisher must report a definitive failure
on the group commit for lit to see it early. Successful rounds log the duration and each recorded
source's checks-to-main time. Queue landings use GitHub's merge timestamp and direct landings use
the time lit observes the successful push.

To predict a landing before admission, run `lit preview OWNER/REPO PR_NUMBER [PR_NUMBER ...] --repo batch.git --out observation.json`. It combines the source revisions with the latest assigned queue predecessor and records the source snapshot, queue snapshot, computed time and predicted tree. It also reports earlier entries whose commits are still unknown. After fetching the protected landing, compare it with the saved prediction using `python -m concurrent_merge.projection --repo batch.git --observation observation.json --landed LANDED_SHA`. Prediction uses local Git objects and reads GitHub without requesting CI or publishing a check.

To measure how often early assembly predicts the eventual protected tree, run `python -m concurrent_merge.projection --repo batch.git --queue archived-queue.json --sources ready.json --landed LANDED_SHA`. Use a queue snapshot from `collect` and exact source heads from the same observation. The replay builds trial Git objects on then-current main and on the latest assigned predecessor before the selected sources. It reports unresolved preceding entries, tree equality and source ancestry. It creates no tested ref or check status.

Run the engine regression tests with `python -m unittest discover -s tests -v`.

## Compositional integration (research)

`concurrent_merge/frontier.py` lands a change on its own test passes when no other change in flight shares a test unit with it, and runs only the overlaps when one does. [docs/compositional-integration.md](docs/compositional-integration.md) sets out its model, assumptions, safety invariant, costs and what is still open. Its simulator and benchmarks are synthetic and make no claim about production throughput.

To see what it would decide on your own batches without changing anything, pass a unit store to `run`:

```
lit run queue.json --repo batch.git --state state \
  --shadow-store units --shadow-job suite --test python3 -m unittest
```

lit then writes `shadow.json` next to the run's `result.json`: the groups Frontier would have formed, the tests each would have had to run, and which changes it would have landed without running anything that the full suite then failed. `lit shadow queue.json --repo batch.git --store units --job suite` gives the same decision without running anything. Add `--shadow-proofs DIR` (or `--proofs DIR`) with a store that `proof take` filled, and each PR's own signed CI run counts as evidence for it too.

Give the shadow the same `--discover` patterns (and `--strip`) as `cached-units`, or `--shadow-discover` and `--shadow-strip` on `run`, and it also lists test files with no passing footprint as `unrecorded`. A file a PR adds must run with that PR's group, and one already on main leaves nothing landing unrun. lit records its own suite this way, one process per file:

```
lit cached-units --store units --job unit --workdir . \
  --each 'env PYTHONPATH=tests python3 -m unittest tests/{}' --discover 'tests/test_*.py' --strip tests/
```

Run each file on its own. `unittest discover -p FILE` opens every file in the directory, so every unit would read every test file.

## License

lit is licensed under the [Apache License, Version 2.0](LICENSE). Copies and derivative works must keep the [NOTICE](NOTICE) file.

## Inspired by

lit's code is its own. Its design was inspired by ideas from other version control work: entity-level merging in [Weave](https://github.com/Ataraxy-Labs/weave), the conflict representation in [Jujutsu](https://docs.jj-vcs.dev/latest/conflicts/), batch integration in [git-ai / graft](https://github.com/feder-cr/git-ai), and patch dependencies in [Pijul](https://pijul.org/manual/theory.html). None of their code is included, and lit does not need them installed.
