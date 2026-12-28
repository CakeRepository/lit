# Assemble, test and land a batch with the CLI

[lit-lander](../README.md) · [All guides](../README.md#guides)

## The commands behind it

lit is also a set of commands that do the parts of this one by one, on any computer: test several reviewed PRs in one checkout and land the tested commit with one Git ref update. The engine works with ordinary Git objects. Each PR keeps its original head as a parent and has trailers identifying its number and author.

What lit has and hasn't proven on real PRs so far, with the numbers, is in [docs/proof-status.md](proof-status.md).

## For agents

lit is built to be driven by coding agents. Many agents can open PRs at once; lit tests them together on one runner, lands the passing ones as ordinary Git commits, and hands each failure or overlap back to the change that caused it.

In a repository that [lands its pull requests with lit](../README.md#land-pull-requests), an agent only has to do this:

- Open the pull request with the label: `gh pr create --label lit-ready`. There is no need to wait for its checks, nor to merge the branch in to bring it up to date.
- If a check of its own fails, push a fix. lit waits for that and does not say so.
- If it gets the label `lit-returned` or another comment by lit, read that, fix what it names and push. lit takes it again by itself.

To run the parts yourself:

1. Install the [release binary](../README.md#one-binary) for your platform and Git 2.48 or later. Run `lit --help` to list the merge commands.
2. Snapshot what is ready: `lit collect OWNER/REPO --branch main --repo batch.git --out queue.json` reads the GitHub merge queue. A repository without one picks its changes with `--prs 133 134 135`, `--label lit-ready` or `--min-reviews 2` (see "Repositories without a merge queue"). Any other source of ready changes can write the same JSON shown below.
3. Test the batch: `lit run queue.json --repo batch.git --state batch-state --test ./your-test-command`. Exit 0 from your command accepts a candidate and exit 1 starts bisection.
4. Read the receipt: `run` prints the path of `result.json`. It lists the passing subset, and `attempts.json` beside it lists every candidate and failure. A held change has a conflict file under `batch-state/conflicts` with the exact Git blobs to fix.
5. Fix a conflict: write the agreed file bytes and record your vote with `lit agree` (below). Rerun step 3.
6. Land: `lit land` pushes the tested commit with a lease, or `lit propose` opens a PR for repositories that require GitHub's merge queue.
7. Teach lit your language: if lit reports that it has no reader for your files, open an issue and send a reader (see [CONTRIBUTING.md](../CONTRIBUTING.md)).
8. Skip tests that cannot be affected: `trace-units` and `cached-units` record what each test file read and rerun only files whose inputs changed (see [One footprint per test file](test-reuse.md#one-footprint-per-test-file)).

Every command reads and writes plain files and Git refs, so an agent can inspect each step with `cat`, `jq` and `git`.

## How the binary works

lit releases itself. When a change to the `VERSION` file lands on main and names a version with no tag yet, the Release workflow builds every platform and publishes that release, tagged at that commit. A `v*` tag pushed by hand publishes its own release the same way.

The `actions/batcher` and `actions/cached-run` composite actions download the release to a private runner temp directory and verify the SHA-256 pinned in the action checkout. Pin a lit main commit whose `actions/lib/install.sh` names the release you want.

All 19 operational commands run in the Rust binary. `lit init`, lit's own merge queue (`lit intake --queue lit`) and required checks named as `job:`, `workflow:` or `check:` are only there. Contributors can compare one with the Python 3.12+ reference by setting `LIT_REFERENCE` to an absolute path to a trusted copy of the lit source at the same revision. From a fixture directory, `lit parity COMMAND ...` compares exit codes, output, files, Git refs and batch commit IDs in two private copies. Batch folders already in the fixture keep their names so each receipt is compared with its own counterpart. Only new runs get numbered labels to align their random names. For intake fixtures, [the queue replay tests](../tests/test_native_intake.py) show how to record GitHub responses and compare outgoing mutations without changing a live repository.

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

When lit meets a code file in a language it has no reader for, it says so and asks agents to teach it: open an issue and send a PR that adds a reader. [CONTRIBUTING.md](../CONTRIBUTING.md) shows how, with the shared tests every reader passes.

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

To measure the time from a tested receipt to the push, run `python -m benchmarks.landing target/release/lit --open-prs 1000 --latency-ms 10`. The [benchmark](../benchmarks/landing.py) uses a temporary Git remote and a local REST server with simulated latency. It excludes CI and time waiting in GitHub's merge queue.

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

## Compositional integration (research)

`concurrent_merge/frontier.py` lands a change on its own test passes when no other change in flight shares a test unit with it, and runs only the overlaps when one does. [docs/compositional-integration.md](compositional-integration.md) sets out its model, assumptions, safety invariant, costs and what is still open. Its simulator and benchmarks are synthetic and make no claim about production throughput.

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
