# Follow a merge through release

[lit-lander](../README.md) · [All guides](../README.md#guides)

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
