# lit-lander

**A merge queue for GitHub Actions that tests pull requests together.** Give a PR the `lit-ready` label and get back to building. lit-lander tries it alongside the other ready changes, checks the result against `main`, and lands the passing group once the required checks and reviews are in.

[Quick start](#land-pull-requests) · [How it works](#what-happens-to-a-pull-request) · [For coding agents](#for-agents) · [Guides](#guides) · [Releases](https://github.com/CakeRepository/lit/releases)

## Three green PRs walk into a branch

Imagine a bakery app with three pull requests ready before lunch.

| PR | Change | Its own tests |
| --- | --- | --- |
| #41 | Rename `bake()` to `bakeBread()` and update every caller | 🟢 Pass |
| #42 | Add a croissant that calls `bake()` | 🟢 Pass |
| #43 | Fix the typo in “sourdough” | 🟢 Pass |

Put them together and the croissant calls a function that no longer exists. 🥐

When the batch fails CI, lit-lander tests smaller groups to find a combination that passes. The spelling fix can still land while you sort out the missing function.

## Land pull requests

You’ll need a GitHub repository with tests running on GitHub Actions. The default setup uses the repository’s workflow token. You can run it without a separate server or GitHub App. If your branch already requires GitHub’s merge queue, [keep it and batch ahead of it](#batch-ahead-of-githubs-merge-queue).

### 1. Install the CLI

The project is **lit-lander**. The command is still **`lit`**.

On Linux or macOS, the [installer](install.sh) checks the download and puts `lit` in `~/.local/bin`.

```sh
curl -fsSL https://raw.githubusercontent.com/CakeRepository/lit/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
```

On Windows, [download the release](https://github.com/CakeRepository/lit/releases/latest) for your CPU, compare `Get-FileHash -Algorithm SHA256` with `SHA256SUMS`, and rename the executable to `lit.exe`. Use `.\lit.exe` in PowerShell if it’s in your current directory.

### 2. Preview the queue

From your checkout, run the preview first. For a private repository, sign in with `gh auth login`.

```sh
lit init --dry-run
```

Read the proposed changes and any warnings about branch rules, permissions or workflow triggers. When you’re ready, generate the files and inspect the diff.

```sh
lit init
git status --short
git diff
```

Review the new `.github/workflows/lit.yml` file too. Commit the workflow changes and merge the setup PR yourself. The first run creates the label.

### 3. Send up a PR 🚀

Add `lit-ready` in GitHub, or use the GitHub CLI on a trusted pull request in the same repository.

```sh
gh pr edit 43 --add-label lit-ready
```

Replace `43` with your PR number. Remove the label to leave the queue.

> [!IMPORTANT]
> Anyone who can add the label can request a landing under your branch rules. Batch tests can access secrets, including for Dependabot changes. Review what you label. Keep PR code out of the job that writes to the repository. Forks and workflow changes need separate handling with the default setup. [Read the setup and permissions guide](docs/queue.md#what-to-know-before-you-use-it).

## What happens to a pull request

- **While checks run**, the queue can already test a batch against the target branch. If the branch moves, the batch needs fresh validation.
- **When the batch passes**, the queue waits for each PR’s checks and required approvals. A single PR already up to date can land on its own.
- **When a batch fails**, the queue tests smaller groups. In the default setup, a PR that fails twice on its own gets a comment and `lit-returned` unless the branch fails without it too. Push a fix and the queue picks it up again.

GitHub merges PRs one at a time in the default setup. If it stops partway through, the queue tests the branch again. For the exact guarantees, see [what we’ve verified](docs/proof-status.md).

### How long it takes

In a [six-day simulation](docs/queue.md#how-long-it-takes) with 22 PRs per day and 20-minute tests, half the PRs landed within **25 minutes of labeling**, including their own tests. Your runners, reviews and failure rate set the pace. [Try the benchmark with your workload](benchmarks/landing_days.py).

## For agents

Have several coding agents working at once? Give each its own branch and put this in `AGENTS.md` or `CLAUDE.md`.

> Open a PR with `gh pr create --label lit-ready`. Fix any failing checks on your PR. If you see `lit-returned`, read the comment, fix the problem and push to the same branch. Leave `lit/` branches to the queue.

## Guides

| I want to… | Start here |
| --- | --- |
| Configure the queue, costs or a GitHub App | [Queue setup](docs/queue.md) |
| Assemble and test a batch myself | [CLI walkthrough](docs/cli.md#run-a-batch) |
| Resolve two edits to the same file | [Structural merges](docs/cli.md#structural-merges-and-author-agreement) |
| Undo one change in a batch | [Back out a change](docs/cli.md#take-a-change-back-out) |
| Find out when a commit reached an environment | [Follow a merge through release](docs/releases.md) |
| Reuse test results when inputs match | [Test records and audits](docs/test-reuse.md) |
| Try a landing without pushing it | [Predict a landing](docs/batcher.md#predict-a-landing) |
| Teach the merge engine a language | [Contributing](CONTRIBUTING.md) |

## One binary

Download the executable for your OS and CPU from the [v0.1.52 release](https://github.com/CakeRepository/lit/releases/tag/v0.1.52). The Linux builds statically link musl. The macOS assets begin with `lit-darwin-` and the Windows assets end in `.exe`. Each platform ships `amd64` (Intel/AMD x86-64) and `arm64` builds.

<details>
<summary>Verify and install a Linux amd64 binary by hand</summary>

For example, install the Linux amd64 release under your home directory:

```sh
release=https://github.com/CakeRepository/lit/releases/download/v0.1.52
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

</details>

## With a GitHub App

If branch rules keep the workflow token from landing PRs, [configure an App for the built-in queue](docs/queue.md#with-a-github-app). The command, workflow names and `CakeRepository/lit` action paths stay the same.

## Batch ahead of GitHub's merge queue

If GitHub already manages your queue, lit-lander can collect ready PRs into one batch PR for GitHub to validate. This setup uses a GitHub App. [Read the batcher guide](docs/batcher.md) for permissions, required checks, retries and ways to control batch size.

<details>
<summary>Show the pinned GitHub Actions workflow and key setup</summary>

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
      - uses: CakeRepository/lit/actions/batcher@b621a504a06ca3242e09d46019fe42fd50336d7d  # installs lit v0.1.52
        with:
          token: ${{ steps.app.outputs.token }}
          context: CI / tests  # a commit status; for a job of GitHub Actions see above
```

On GitHub.com, [`deployment: false`](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/control-deployments) keeps scheduled passes out of the deployment history. Omit it on hosts that lack this option or when using custom deployment protection rules. The branch restriction must be enforced in the environment settings. The job condition alone cannot protect the key from a different workflow.

</details>

## License

lit-lander is licensed under the [Apache License, Version 2.0](LICENSE). Keep the [NOTICE](NOTICE) file with copies and derivative works.

## Inspired by

We drew ideas from [Weave](https://github.com/Ataraxy-Labs/weave) for merging individual declarations, [Jujutsu](https://docs.jj-vcs.dev/latest/conflicts/) for representing conflicts, [git-ai / graft](https://github.com/feder-cr/git-ai) for batching changes, and [Pijul](https://pijul.org/manual/theory.html) for patch dependencies. lit-lander includes none of their code and runs independently.
