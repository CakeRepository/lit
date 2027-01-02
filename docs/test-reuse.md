# Record what a test job consumed

[lit-lander](../README.md) · [All guides](../README.md#guides)

`trace` runs one job under `strace` in a fresh detached checkout and writes a footprint. Every path the job opened, executed, inspected or listed before it wrote that path counts as an input. Checkout inputs are recorded as the traced commit's Git entries: file modes and blob IDs, directory listings, and paths the job looked for and did not find. Files read outside the checkout are hashed, and environment variables are recorded as hashes. Reads of the checkout's own `.git` mark the job as revision-specific, and network connections are listed.

```sh
lit trace --repo batch.git --commit TESTED_SHA --out portal.footprint.json --test ./run-portal-tests
lit reuse portal.footprint.json --repo batch.git --candidate NEXT_SHA [NEXT_SHA ...]
```

`reuse` compares each candidate's tree with the footprint and prints `reusable` with the expected exit code, or `run` with the inputs that differ. It executes nothing unless you ask. Add `--environment` to compare the current environment and `--host` to compare the toolchain files on this machine. Add `--verify` to run the job on each candidate as well and report whether the prediction matched the actual exit code. Use `--ignore-env PATTERN` at trace time for variables that legitimately change per run, such as a run ID, and only after confirming the job does not read them.

A footprint is an observation of one execution under Linux `strace`. It does not confine the job, and a later run can read data the earlier one did not. A prediction alone cannot authorize a protected GitHub status; the required checks still run.

### Which checkout did the test see?

Run the footprint commands from the root of a full checkout, or pass that root with `--workdir` where supported. A shallow clone is fine if it contains the full working tree. You can still select individual tests.

Git can report a clean working tree while leaving tracked files out of a sparse checkout. A test that checks whether a file exists could then give two different answers at the same commit. Lit checks the index for `skip-worktree` and `assume-unchanged` entries before recording or reusing an in-place footprint. If it finds either, `cached-units` stops. `cached-run` runs the command without caching and returns its exit status. Use a separate full checkout to keep your current checkout as it is.

An unchecked record cannot count toward a quorum with a checked one, even when both list the same inputs.

On upgrade, `unchecked_index` means a prior record lacks evidence of this check. Lit runs the affected jobs or tests again, including when considering imported proofs or planning with `--affected-by`. Refresh records with your usual trusted run. Footprints from a fresh detached checkout created by Lit remain eligible.

### When a file becomes a directory

A test can use a directory listing to find folders without opening a single child. Replace a file called `sample` with a folder of the same name and the test may give a different answer. Editing just the file contents leaves that observation unchanged.

LIT records the kind of each Git-visible child alongside its name. Both `--listings exact` and `--listings names` check for a change of kind, including a switch to or from a symlink. The latter still filters additions and removals by the names a resolver could use. Use `exact` for tests that depend on the full set of names. Neither setting captures enumeration order or empty directories invisible to Git. Keep the checkout stable. If the trace sees a write to a pre-existing untracked child of a listed directory, LIT withholds the new record.

Upgrade recorders and readers together. Older readers ignore the new field. A listing without kind evidence needs a fresh run unless the trace already tracked every child directly with its mode. Two proofs with different kind evidence cannot supply a joint vote.

### When an environment exclusion changes

`cached-run`, `cached-units` and `dotnet-units` accept a finite `--audit-rate` from 0 to 1 inclusive. For example, `0.02` samples 2% of eligible passes. A malformed rate such as `NaN` stops the command before it runs tests or reuses a pass. A zero rate still respects the minimum sample required by an audit book. Preserving .NET audits requires a positive rate.

`cached-run` and `cached-units` check that today's settings still permit every environment pattern the earlier run ignored. Removing an `--ignore-env` pattern or switching to `--strict-env` can require another run. Even if a variable is absent today, it could have been set when the test passed. The same check applies to units from a proof store. Unit plans report `environment_policy` for an incompatible local record.

Pattern order and duplicates do not matter. LIT requires the original pattern or an explicit `*` covering every name. Replacing a pattern with a different glob can cause a conservative rerun. An ordinary passing trace under the new settings restores reuse without clearing the store. Keep the same or newer LIT version on all readers. Older versions can still accept the old record.

### When a job disproves a cached pass

If a shadow run or an enforce audit fails after `cached-run` predicted success, LIT retires every earlier pass for that job and argument list. Falling back to an older matching pass could repeat the same mistake. The next use must run the command. A fresh complete pass can establish reuse again. A failure on changed inputs that did not match a prediction leaves the other passes alone.

LIT keeps one counter under `<store>/<job>/invalidations/` per disproved command. Each contradiction appends one byte. A pass belongs to the count observed before the job started, so a concurrent pass that finishes late cannot reinstate an earlier result. Existing records start at zero. Keep the counters and footprints together on a trusted local filesystem with atomic append. Use one compatible LIT version across the store and start a fresh store on downgrade or partial restore. Older versions ignore counters.

An audit failure still needs investigation. Check for missing inputs, ignored environment variables and dependence on shared state. This rule applies to whole jobs under `cached-run` and its composite action. Individual unit stores and signed proofs have separate rules.

### When .NET discovery cannot identify the suite

Two projects can define the same fully qualified type name. If either definition declares or inherits tests, the program map cannot distinguish them by name. A passing class can then hide a failing one. Checking that the count is positive would miss this case.

`dotnet-units` stops with an error for ambiguous test type names, a cycle in the mapped test ancestry or an empty class list. This applies in every mode. No new receipt, selection or class checkpoint is written. Use a fresh receipt path for each attempt and run the full suite without a filter when discovery fails. If possible, give the conflicting classes distinct names.

Discovery recognizes methods with attribute names ending in `FactAttribute` or `TheoryAttribute` and follows mapped base classes. A nonempty map cannot prove that it covers every test a custom adapter can discover. Use the ordinary test runner for unsupported suites.

### Changing the .NET test command

A passing class under one set of runner options can fail under another. For example, switching the settings file in `--run` can change a test's verdict even on the same build.

`dotnet-units` includes the parsed argument list in the job's input digest. Quoting that yields the same arguments keeps a pass eligible. Changing the executable, a wrapper, an argument boundary or the position of `{filter}` makes every class in that job run again. LIT fills in the class filter after this comparison, so a different selection can still use the same records.

Use the same `--run` template for recording and validation. When upgrading, run a trusted `refresh` or `sweep` to replace earlier passes. Until then `enforce` runs the full job. The record stores a digest of the command with the other inputs. Test logs can still show arguments. Keep secrets out of the command line. Use separate jobs for behavior that depends on untracked settings, external tools or environment variables.

### .NET module initializers

A module initializer can set a switch before any test method runs. The runtime calls the initializer. In `dotnet-units`, every class now includes the startup code of each mapped project assembly, including the order of calls and the helpers they reach. If project types share a name and a module has an initializer, LIT uses the project assembly bytes because it cannot reliably distinguish the helpers.

Existing .NET class records need one fresh pass. Even when the current build has no initializer, an older record cannot show whether one was removed. Run the usual trusted refresh or sweep to rebuild those records. Other stores are unaffected.

### Tests that read .NET assembly metadata

An SDK build can change the Git revision in `AssemblyInformationalVersionAttribute` while leaving method bodies unchanged. In `dotnet-units`, a class that reaches a recognized assembly metadata read depends on the bytes of every project assembly in the map. The target assembly can be chosen at runtime. This includes calls through helpers, assembly and module attribute APIs, assembly names, module version IDs and file version information. Dynamic type lookups also count these bytes when the mapped program contains a reader.

A test can also read an assembly version through a type name. For example, `typeof(List<Widget>).FullName` includes the assembly identity of `Widget`. Methods that call `Type.AssemblyQualifiedName` or `Type.FullName` depend on the names of project types and the identities of the assemblies that define them. Moving a type or changing an assembly version can rerun those tests. A new informational version alone leaves this dependency unchanged. The full assembly checks above still apply whenever a test also reads that metadata.

The first validation after upgrading reruns affected classes with older keys. Other classes retain their existing keys. A rebuild can cause extra tests if the compiler changes unrelated bytes in an assembly. Keep all readers up to date. The map follows calls in your own assemblies and cannot infer every read hidden inside a third-party library or an external process. Run a full sweep when that distinction matters.

### When a .NET test only checks a file

A class can read `FileInfo.Length` without opening a fixture. It can also check `File.GetUnixFileMode` after reading the bytes. Removing execute permission can break the second test even when the content hash still matches.

For tracked repository files, `dotnet-units` compares the byte length and Unix permission bits seen during a file lookup. An open also compares the content hash. A test that only checked the length can still reuse its pass after a same-size edit with unchanged permissions. For a symbolic link, LIT includes a digest of the literal link target. Changing `sample` to `./sample` can change `LinkTarget` even though both names resolve to the same file.

A regular file can become a link. When `readlink` reported that the path was a regular file, older records could omit the path altogether. LIT keeps this observation and denied access to tracked files.

These checks apply to tracked repository files outside the build output. Keep the checkout stable during recording. Run the full suite for tests that rely on timestamps, ownership, directory permissions or untracked files.

### Which directory did the test read?

A test helper opens `fixtures` and asks for `input.json` relative to that directory. A different `input.json` sits beside the test assembly. Editing `fixtures/input.json` must rerun the helper's test even when the directory listing and file length stay the same.

During `refresh` and `sweep`, LIT uses `strace -y` to read the directory of each descriptor-relative lookup, including the caller's working directory for `AT_FDCWD`. A relative lookup with an unresolved directory descriptor stops recording. Keep the full test fallback enabled and check that the tracer can read the process directories under `/proc`. Absolute paths ignore the directory descriptor.

Version 6 records include these dependencies. Older records can name the wrong file, so all .NET classes run until a trusted `refresh` or `sweep` replaces their passes. Use version 6 records on both sides when preserving audits.

### Interrupted .NET test runs

In `dotnet-units`, a `refresh` withdraws the old passes for selected classes, including audits, before starting the first test. A `sweep` does this for every class. Each checkpoint restores only completed passes alongside the untouched classes. If the job stops after a failure, the next `enforce` runs the failed class and any other selected class without a saved pass. This can repeat some work after an interruption.

A failed test still gives the recorder a result. LIT finishes the other selected classes and reports the failure. If the recorder itself fails, for example because a trace is incomplete or a checkpoint cannot be written, it stops assigning classes and waits for the workers it already started. At most one class per worker can be waiting for the recorder or running. The command fails without a completion receipt. Use a fresh receipt path for each attempt. Keep the full test fallback when recording fails.

Use a single writer per job in a trusted store with atomic file replacement. Keep the latest `dotnet-record.json` when resuming. Restoring an older snapshot can restore a withdrawn pass. The read-only `enforce` and `plan` modes leave the store's class records unchanged.

Parallel .NET tests can interleave file operations. LIT pairs split strace lines by thread and syscall before recording the path and result. A missing or empty trace, an unmatched resumption or a call left unfinished cannot certify a passing class. If a worker exits during a call and strace reports an unknown result (`= ?`), LIT retains the possible file read or absence. An empty pathname in a file descriptor operation does not count as a path observation.

### When a missing file matters

Imagine a test that checks the default settings when there is no `extra.json` beside the test DLL. Adding that file can break the test without changing a single assembly. A test that lists `cases/` can also fail when the build adds another fixture.

During a trusted `refresh` or `sweep`, LIT records failed lookups in the build output and the immediate names and kinds of entries in directories a class observes. For calls with no directory argument, LIT still checks a missing relative name against both the output folder and the repository root. Adding an optional file or changing a listing brings the affected classes back into the run. Editing a file that was only listed leaves the listing unchanged. XML files read as data also count by content.

Keep the build output stable throughout the run. Use ordinary files and directories. For calls with no directory argument, keep the working directory at the repository root or the output folder and avoid duplicate relative names between them. The trace does not model symlink traversal or the order in which a filesystem returns entries.

A class can count files in a repository folder without reading any of them. Replace a file with a folder of the same name and the count changes. LIT checks the names and kinds of immediate tracked children, including symbolic links. Each name has a separate boundary, so a newline in a filename cannot make one entry look like two. Untracked files outside the build output are still outside this check.

Earlier output listings treated links as regular files, and repository listings stored only names. A class with either older listing runs again until a trusted refresh or sweep replaces it.

Output lookups and listings have been required since version 4 of the .NET records. Other test stores are unaffected.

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

LIT retires a disproved prediction as soon as its individual trace returns a failure, before it starts the next file. In enforce mode it also resets the audited signers at that point. If a later test stops the run, those updates survive in the local store and audit book. An unfinished run earns no early credit for passing audits. A batch failure alone does not retire a prediction. LIT waits for the individual trace to confirm the failure.

These updates require persistent storage. A runner that disappears before saving its store or pushing its audit book cannot update other machines. The two writes are separate. If interrupted during either write, discard the affected cache and reconcile the book before reuse.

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

A test can inspect whether a source file is executable. Changing that bit leaves the contents identical, so comparing functions alone would miss the change. LIT only compares functions when both revisions contain a regular file with the same Git mode. This also applies to the starting revision you give `--affected-by`.

An unchanged call can start calling a different function. For example, adding a local `rate` inside `total` changes which function an existing `rate(8)` calls. A test can also inspect the module's exports without calling any function. LIT therefore records a dependency on the parser's complete set of symbol paths and export names for each covered file. A change to either set requires a rerun. A file with unresolved wildcard exports keeps the whole-file check. A body-only edit to an unobserved function can still allow reuse.

A test can import a module and also read it as text, inspect its size or start a child that loads it again. The parent's line coverage can miss all three uses. LIT compares functions only for a path with a single read-only open whose returned descriptor names the same path. A second observed use, even in another process, keeps the whole-file check for that path in that test. Other tests and files keep their own decisions.

This check can disprove a coverage claim. It cannot establish that a report is complete. Use `--symbols` only when the reporter covers the code the unit runs. Leave out files that tests inspect through reflection or via an already loaded module without another file operation.

New records identify these rules with `symbol_coverage: single-open-v3` on each test. Older records, including `bindings-v2` and `inclusive-v1`, still work for unchanged files. After a file changes, its older records need a passing trace before function-level reuse resumes. For shared proofs, update writers, importers and readers together. A mixture of coverage formats requires the whole-file check.

Two passing executions can read the same file and exercise different functions. For each agreed test, `proof take` keeps the functions observed by **any** contributing record on a path covered by **every** record. If one run used `left` and another used `right`, changing either function requires a rerun. Editing a third, unused function can still allow reuse. Missing coverage or a missing table leaves the whole-file check in place for that path. Conflicting tables for the same blob in a job disable function-level reuse for that blob. These rules apply to the imported store. The original signed archives stay unchanged.

When several units use function tables from the same signed job, `proof take` writes that collection once, at the last selected unit from that job. Each file still needs its own agreement. A job with no selected units contributes no tables.

Use a dedicated `--into` directory. Each `proof take` publishes the complete set of eligible records for that invocation. Repeat `--commit` in one command to include several commits. If the quorum increases or a signer loses eligibility, old files may remain on disk but stop counting, even if the new set is empty. Finish the import successfully before using the store. Use separate directories for concurrent imports.

The store's `@lit-proof-store.json` lists current jobs and the SHA-256 of each canonical `proof-signers.json`. Publication starts with an empty set so an interrupted write cannot publish a partial import. A missing or mismatched signer index makes that job ineligible. The index checks consistency and does not authenticate the store itself. Keep the directory outside the test job's write access. Ordinary caches without either index still work, and older proof stores use their existing signer lists. Refresh an older proof store before reuse and use a reader that understands the new index.

Use the same `--audit-book` for `proof take` and `cached-units`. Each import remembers the last reset time and failure count for contributors who have failed an audit. When a signer fails an audit, the next plan stops using that signer's earlier imports, even if they are already on disk. This also retires any agreement that included the signer. A later clean streak does not bring those files back. Other signers' independent results remain eligible.

After a reset, run `proof take` again with the current book and fresh proofs. Older imports lack the reset history, so Lit runs those files locally unless another eligible store supplies them. Use an updated reader on every worker. A worker that runs without the book cannot see a reset.

Workers in one CI job can share the same local `--audit-book` on a filesystem that supports file locks and atomic replacement. Use a separate writable result store for each worker. Lit locks a sibling file such as `book.json.lock` while merging the counts. Tests still run in parallel. Leave the lock file in place, even when it is empty. An interrupted process releases its lock automatically.

If one worker reports a failed audit while another is testing the same signer's proof, the failure resets trust. The late worker still reports the tests it ran. Only passes planned after the reset can earn new credit for that signer. Other signers keep their own counts.

Upgrade all writers together. Keep the book and its lock in a trusted directory outside the checkout. Pull once before starting workers and push once after they have all finished. A local lock cannot coordinate independent copies of the book on separate machines. If the book is unreadable or replaced during validation, stop and reconcile it before publishing.

CI keeps the book at `refs/heads/lit/audits`, fetched before the run and pushed after it. The push fails rather than overwrite a newer book:

```sh
lit proof book-pull book.json --remote https://github.com/OWNER/REPO.git
lit proof take ... --quorum 2 --audit-book book.json --into /tmp/proofs
lit cached-units ... --proof-store /tmp/proofs --audit-book book.json
lit proof book-push book.json --remote https://github.com/OWNER/REPO.git
```

Run the jobs that write the book in one concurrency group, and let only CI's token push `refs/heads/lit/audits` (a ruleset can do that), because whoever can write the book can clear a signer's record.
