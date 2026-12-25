"""Run lit's composite actions the way a runner does and check they leave the runner cleanable.

A self-hosted runner deletes its _work/_actions folder before each job. If lit leaves a file in its own action
checkout, or leaves one the runner's user doesn't own, every later job on that runner fails at Set up job. That
broke all three orchestrator runners of a repository using lit on Nov 25 2026: the batcher ran as root in a container job and
importing lit wrote root-owned __pycache__ into the action folder.

These tests copy lit into a scratch "action folder", run each action's own step script from its action.yml
with the environment a runner gives it, and compare the folder before and after. When the tests run as root
(lit's CI runs them in a container, like that repository's jobs), the folders belong to another user first, so they
also prove that nothing is left that the runner's user couldn't remove.
"""

import hashlib
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

REPO = pathlib.Path(__file__).resolve().parent.parent
RUNNER_UID = 4242  # stands in for the runner's own user when the tests run as root
AS_ROOT = hasattr(os, "geteuid") and os.geteuid() == 0


def step(action):
    """The env block and run script of an action's single composite step, read from its action.yml."""
    lines = (REPO / "actions" / action / "action.yml").read_text().splitlines()
    env, script, i = {}, [], 0
    while i < len(lines):
        stripped = lines[i].strip()
        if stripped == "env:":
            indent = len(lines[i]) - len(lines[i].lstrip())
            i += 1
            while i < len(lines) and len(lines[i]) - len(lines[i].lstrip()) > indent:
                key, _, value = lines[i].strip().partition(": ")
                env[key] = value
                i += 1
            continue
        if stripped == "run: |":
            indent = len(lines[i]) - len(lines[i].lstrip())
            i += 1
            body = []
            while i < len(lines) and (not lines[i].strip() or len(lines[i]) - len(lines[i].lstrip()) > indent):
                body.append(lines[i])
                i += 1
            pad = min(len(b) - len(b.lstrip()) for b in body if b.strip())
            script = [b[pad:] for b in body]
            continue
        i += 1
    return env, "\n".join(script) + "\n"


def snapshot(root):
    return {
        str(p.relative_to(root)): (p.stat().st_uid, p.stat().st_mtime_ns if p.is_file() else 0)
        for p in sorted(root.rglob("*"))
    }


class ActionMetadataTests(unittest.TestCase):
    def test_caller_job_results_are_only_passed_as_an_input(self):
        # GitHub evaluates expressions even in input descriptions. The caller alone has a needs context.
        action = (REPO / "actions/batcher/action.yml").read_text()
        self.assertNotRegex(action, r"\$\{\{[^}]*\bneeds\s*(?:\.|\[)")
        env, _ = step("batcher")
        self.assertEqual(env["LIT_NEEDS"], "${{ inputs.needs }}")


class ActionHygieneTests(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="lit-hygiene-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        # What the runner downloads for "uses: CakeRepository/lit/actions/x@sha".
        self.root = self.tmp / "_actions" / "CakeRepository" / "lit" / "sha"
        for part in ("actions", "concurrent_merge"):
            shutil.copytree(
                REPO / part, self.root / part, ignore=shutil.ignore_patterns("__pycache__", "*.pyc")
            )
        self.workspace = self.tmp / "workspace"
        self.workspace.mkdir()
        self.runner_temp = self.tmp / "_temp"
        self.home = self.runner_temp / "_github_home"
        self.home.mkdir(parents=True)
        for name in ("output", "summary"):
            (self.runner_temp / name).touch()
        # Exercise the download, pin and dispatch offline. CI also runs both
        # composite actions against the real release under the runner's account layout.
        self.tools = self.tmp / "tools"
        self.tools.mkdir()
        self.asset = self.tools / "asset"
        self.asset.write_text("""#!/usr/bin/env bash
set -eu
case "$1" in
  intake) mkdir -p "$HOME/.cache/lit/scratch"; echo "fixture intake" >&2; printf 'arg %s\n' "$@" >&2; exit 1 ;;
  cached-run)
    while [[ "$1" != --receipt ]]; do shift; done
    receipt="$2"
    while [[ "$1" != --test ]]; do shift; done
    shift
    status=0
    "$@" || status=$?
    echo '{"mode":"shadow","job":"probe","decision":"ran"}' > "$receipt"
    exit "$status" ;;
  --internal-action-receipt) echo decision=ran >> "$GITHUB_OUTPUT"; echo 'lit shadow: ran probe' >> "$GITHUB_STEP_SUMMARY" ;;
  *) exit 2 ;;
esac
""")
        # A local transport copies only the named asset. All checksum and temp
        # path handling still runs in the production installer.
        curl = self.tools / "curl"
        curl.write_text("""#!/usr/bin/env bash
set -eu
while [[ "$1" != --output ]]; do shift; done
case "${3#https://github.com/CakeRepository/lit/releases/download/}" in
  v0.1.41/lit-* | v9.9.9/lit-*) cp "$LIT_FIXTURE_ASSET" "$2" ;;
  v9.9.9/SHA256SUMS) cp "$LIT_FIXTURE_SUMS" "$2" ;;
  *) exit 22 ;;
esac
""")
        curl.chmod(0o755)
        # This fixture does not trace. Keep the real-action dispatch path under
        # test on developer machines without strace.
        (self.tools / "strace").write_text("#!/bin/sh\nexit 1\n")
        (self.tools / "strace").chmod(0o755)
        manifest = self.root / "actions/lib/v0.1.41.sha256"
        names = [line.split()[1] for line in manifest.read_text().splitlines()]
        self.assertEqual(len(set(names)), 6)
        digest = hashlib.sha256(self.asset.read_bytes()).hexdigest()
        manifest.write_text("".join(f"{digest}  {name}\n" for name in names))
        if AS_ROOT:
            for p in [self.tmp, *self.tmp.rglob("*")]:
                os.chown(p, RUNNER_UID, RUNNER_UID)
        self.before = snapshot(self.root)

    def run_action(self, action, inputs, extra_env=None):
        template, script = step(action)
        env = {k: v for k, v in os.environ.items() if not k.startswith(("PYTHON", "GITHUB_", "RUNNER_"))}
        for key, value in template.items():
            name = value.removeprefix("${{ inputs.").removesuffix(" }}")
            env[key] = inputs.get(name, "")
        env.update(
            GITHUB_ACTION_PATH=str(self.root / "actions" / action),
            GITHUB_WORKSPACE=str(self.workspace),
            GITHUB_OUTPUT=str(self.runner_temp / "output"),
            GITHUB_STEP_SUMMARY=str(self.runner_temp / "summary"),
            RUNNER_TEMP=str(self.runner_temp),
            HOME=str(self.home),
            PATH=str(self.tools) + os.pathsep + env["PATH"],
            LIT_FIXTURE_ASSET=str(self.asset),
        )
        env.update(extra_env or {})
        # The runner's own shell line for "shell: bash".
        return subprocess.run(
            ["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", script],
            env=env, capture_output=True, text=True, timeout=300,
        )

    def assert_runner_can_clean(self, done):
        log = done.stdout + done.stderr
        self.assertEqual(snapshot(self.root), self.before, "lit changed its action folder\n" + log)
        self.assertNotIn("::warning title=lit wrote", log)
        self.assertNotIn("::error title=lit left", log)
        if AS_ROOT:
            foreign = [str(p) for p in self.tmp.rglob("*") if p.lstat().st_uid != RUNNER_UID]
            self.assertEqual(foreign, [], "files the runner's user could not remove\n" + log)

    def test_cached_run_leaves_the_runner_cleanable(self):
        # The test command itself imports lit without -B: the guard must cover Python that lit starts too.
        probe = f"python3 -c 'import sys; sys.path.insert(0, \"{self.root}\"); import concurrent_merge.engine'"
        done = self.run_action(
            "cached-run",
            {"job": "probe", "run": probe, "store": str(self.tmp / "store"), "mode": "shadow",
             "audit-rate": "0.1", "working-directory": str(self.tmp), "extra-args": ""},
        )
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assert_runner_can_clean(done)
        self.assertIn("decision=ran", (self.runner_temp / "output").read_text())
        self.assertIn("lit shadow: ran probe", (self.runner_temp / "summary").read_text())

    def test_batcher_leaves_the_runner_cleanable_even_when_it_fails(self):
        # No GitHub here: the pass fails at its first API call, after importing lit and creating its Git cache
        # under HOME, which is the part that has to stay cleanable.
        done = self.run_action(
            "batcher",
            {"token": "x", "context": "CI / tests", "label": "lit-ready", "branch": "main",
             "repository": "example/repo", "cache-dir": "", "max-batch": ""},
            {"GITHUB_API_URL": "http://127.0.0.1:9", "LIT_GITHUB_API": "rest"},
        )
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("fixture intake", done.stderr)
        self.assert_runner_can_clean(done)

    def test_batcher_passes_its_inputs_on(self):
        def asked(**inputs):
            inputs = {name.replace("_", "-"): value for name, value in inputs.items()}
            done = self.run_action("batcher", {"repository": "o/r", "branch": "main", "token": "x", **inputs})
            self.assertIn("fixture intake", done.stderr)
            return [line[4:] for line in done.stderr.splitlines() if line.startswith("arg ")]
        plain = ["intake", "o/r", "--branch", "main", "--context", "CI / tests"]
        self.assertEqual(asked(context="CI / tests")[:6], plain)
        own = asked(context="workflow:CI\nworkflow:Unit: a & b\n", queue="lit", dispatch="lit.yml", land="squash",
                    after="deploy.yml\nmy docs.yml\n", pr_checks="PR title", early_boarding="false")
        self.assertEqual(own[4:21], [
            "--context", "workflow:CI", "--context", "workflow:Unit: a & b", "--pr-check", "PR title", "--queue", "lit",
            "--dispatch", "lit.yml", "--land", "squash", "--after", "deploy.yml", "--after", "my docs.yml",
            "--no-early-boarding"])
        # Ahead of GitHub's queue early boarding is off unless asked for; lit's own queue does it by itself.
        for queue, early, flags in [("", "true", ["--early-boarding"]), ("", "false", []), ("", "", []), ("lit", "true", [])]:
            with self.subTest(queue=queue, early=early):
                args = asked(context="t", queue=queue, early_boarding=early)
                self.assertEqual([a for a in args if "early" in a], flags)

    def test_a_workflow_can_name_the_release_itself(self):
        digest = hashlib.sha256(self.asset.read_bytes()).hexdigest()
        names = [line.split()[1] for line in (self.root / "actions/lib/v0.1.41.sha256").read_text().splitlines()]
        sums = self.tools / "sums"
        sums.write_text("".join(f"{digest}  {name}\n" for name in names))
        if AS_ROOT:
            os.chown(sums, RUNNER_UID, RUNNER_UID)
        good = hashlib.sha256(sums.read_bytes()).hexdigest()
        for version, checksums, said in [
            ("v9.9.9", good, "fixture intake"),
            ("v9.9.9", "0" * 64, "checksum mismatch for the SHA256SUMS of v9.9.9"),
            ("v9.9.9", "", "version must look like v1.2.3"),
            ("../v9.9.9", good, "version must look like v1.2.3"),
        ]:
            with self.subTest(version=version, checksums=checksums):
                inputs = {"token": "x", "context": "t", "version": version, "checksums": checksums}
                done = self.run_action("batcher", inputs, {"LIT_FIXTURE_SUMS": str(sums)})
                self.assertIn(said, done.stderr)
                self.assertEqual("fixture intake" in done.stderr, said == "fixture intake")
                self.assert_runner_can_clean(done)

    def path_without(self, *hidden):
        """A folder to use as PATH that holds everything on this machine's PATH except the hidden commands.

        Hiding a command by listing the ones to keep also hid whatever the list forgot, and whatever could not
        be reached through a link on the machine running the tests, and the guard's cleanup failed with it (#105).
        """
        farm = pathlib.Path(tempfile.mkdtemp(prefix="lit-hygiene-path-"))
        self.addCleanup(shutil.rmtree, farm, ignore_errors=True)
        for folder in filter(None, os.environ["PATH"].split(os.pathsep)):
            try:
                names = os.listdir(folder)
            except OSError:
                continue
            for name in names:
                if name not in hidden:
                    try:
                        os.symlink(os.path.join(os.path.abspath(folder), name), farm / name)
                    except FileExistsError:
                        pass  # the first folder on PATH wins, as it does in a shell
        return str(farm)

    def test_without_strace_still_runs_the_job_and_gives_its_files_back(self):
        path = self.path_without("strace")
        done = self.run_action("cached-run", {"run": "mkdir out; exit 13", "working-directory": str(self.workspace)},
                               {"PATH": path, "LC_ALL": "C"})
        log = done.stdout + done.stderr
        self.assertEqual(done.returncode, 13, log)
        self.assertIn("strace is not installed", done.stdout)
        self.assertTrue((self.workspace / "out").is_dir())
        self.assertNotIn("command not found", log)
        self.assertEqual(list(self.runner_temp.glob("lit-guard.*")), [], log)
        self.assert_runner_can_clean(done)

    def test_guard_cleans_up_with_the_path_it_started_with(self):
        # A step that loses PATH before it ends must not take the cleanup's tools with it.
        script = (
            'source "$GITHUB_ACTION_PATH/../lib/guard.sh"\n'
            'mkdir -p "$GITHUB_ACTION_PATH/../../concurrent_merge/__pycache__"\n'
            'PATH=/nonexistent\n'
        )
        env = dict(os.environ, GITHUB_ACTION_PATH=str(self.root / "actions" / "batcher"), LC_ALL="C",
                   RUNNER_TEMP=str(self.runner_temp), HOME=str(self.home), GITHUB_WORKSPACE=str(self.workspace))
        done = subprocess.run(["bash", "-eo", "pipefail", "-c", script], env=env, capture_output=True, text=True)
        log = done.stdout + done.stderr
        self.assertEqual(done.returncode, 0, log)
        self.assertNotIn("command not found", log)
        self.assertIn("::warning title=lit wrote into its action folder::", done.stdout)
        self.assertEqual(snapshot(self.root), self.before)
        self.assertEqual(list(self.runner_temp.glob("lit-guard.*")), [], log)

    def test_guard_hands_back_its_own_folder_when_it_cannot_remove_it(self):
        # No rm at all (#105). A file of the guard's own that is older than its marker is handed back by nothing
        # else. A clock too coarse to tell the listing from the marker hid this most of the time, so age it.
        script = (
            'source "$GITHUB_ACTION_PATH/../lib/guard.sh"\n'
            'touch -d 2001-01-01 "$lit_guard_dir/before"\n'
        )
        env = dict(os.environ, GITHUB_ACTION_PATH=str(self.root / "actions" / "batcher"),
                   RUNNER_TEMP=str(self.runner_temp), HOME=str(self.home), GITHUB_WORKSPACE=str(self.workspace),
                   PATH=self.path_without("rm"), LC_ALL="C")
        done = subprocess.run(["bash", "-eo", "pipefail", "-c", script], env=env, capture_output=True, text=True)
        log = done.stdout + done.stderr
        self.assertEqual(done.returncode, 0, log)
        self.assertIn("rm: command not found", done.stderr)
        self.assertIn("::warning title=lit could not remove its scratch folder::", done.stdout)
        self.assertEqual(len(list(self.runner_temp.glob("lit-guard.*/before"))), 1, log)
        self.assert_runner_can_clean(done)

    def test_selects_the_pinned_asset_for_each_runner(self):
        script = """
uname() { if [[ $1 == -s ]]; then echo "$KERNEL"; else echo "$MACHINE"; fi; }
source "$GITHUB_ACTION_PATH/../lib/guard.sh"
source "$GITHUB_ACTION_PATH/../lib/install.sh"
lit_install
basename "$LIT_BIN"
"""
        for kernel, platform in [("Linux", "linux"), ("Darwin", "darwin"), ("MINGW64_NT", "windows")]:
            for cpu, arch in [("x86_64", "amd64"), ("arm64", "arm64")]:
                with self.subTest(kernel=kernel, cpu=cpu):
                    env = dict(os.environ, KERNEL=kernel, MACHINE=cpu, LIT_FIXTURE_ASSET=str(self.asset),
                               PATH=str(self.tools) + os.pathsep + os.environ["PATH"],
                               GITHUB_ACTION_PATH=str(self.root / "actions/batcher"),
                               GITHUB_WORKSPACE=str(self.workspace), RUNNER_TEMP=str(self.runner_temp),
                               HOME=str(self.home))
                    done = subprocess.run(["bash", "-eo", "pipefail", "-c", script], env=env,
                                          capture_output=True, text=True)
                    self.assertEqual(done.returncode, 0, done.stderr)
                    suffix = ".exe" if platform == "windows" else ""
                    self.assertEqual(done.stdout.strip(), f"lit-{platform}-{arch}{suffix}")
                    self.assert_runner_can_clean(done)

    def test_kept_release_is_reused_only_while_it_matches(self):
        cache = self.tmp / "cache.git"
        cache.mkdir()
        if AS_ROOT:
            os.chown(cache, RUNNER_UID, RUNNER_UID)
        script = (
            'source "$GITHUB_ACTION_PATH/../lib/guard.sh"\n'
            'source "$GITHUB_ACTION_PATH/../lib/install.sh"\n'
            'lit_install\n'
            'cmp "$LIT_BIN" "$EXPECTED"\n'
        )

        def install(asset):
            env = dict(os.environ, LIT_FIXTURE_ASSET=str(asset), LIT_CACHE=str(cache), EXPECTED=str(self.asset),
                       PATH=str(self.tools) + os.pathsep + os.environ["PATH"],
                       GITHUB_ACTION_PATH=str(self.root / "actions/batcher"),
                       GITHUB_WORKSPACE=str(self.workspace), RUNNER_TEMP=str(self.runner_temp),
                       HOME=str(self.home))
            return subprocess.run(["bash", "-euo", "pipefail", "-c", script], env=env,
                                  capture_output=True, text=True)

        done = install(self.asset)
        self.assertEqual(done.returncode, 0, done.stderr)
        kept = list((cache / "lit-release").glob("*/lit-*"))
        self.assertEqual(len(kept), 1)
        # The next pass needs no download: a transport that would fail is never used.
        offline = self.tmp / "offline"
        done = install(offline)
        self.assertEqual(done.returncode, 0, done.stderr)
        # A changed copy is never run: lit downloads the release again and keeps that instead.
        kept[0].write_text("#!/bin/sh\necho UNVERIFIED >&2\n")
        done = install(self.asset)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(kept[0].read_bytes(), self.asset.read_bytes())
        self.assert_runner_can_clean(done)

    def test_damaged_download_never_runs(self):
        self.asset.write_text("#!/bin/sh\necho UNVERIFIED >&2\nexit 0\n")
        for action in ("cached-run", "batcher"):
            with self.subTest(action=action):
                done = self.run_action(action, {"token": "x", "run": "true", "working-directory": "."})
                self.assertNotEqual(done.returncode, 0)
                self.assertIn("checksum mismatch", done.stderr)
                self.assertNotIn("UNVERIFIED", done.stderr)
                self.assert_runner_can_clean(done)

    def test_cached_run_preserves_failure_status_and_outputs(self):
        done = self.run_action("cached-run", {"run": "exit 17", "working-directory": "."})
        self.assertEqual(done.returncode, 17, done.stdout + done.stderr)
        self.assertIn("decision=ran", (self.runner_temp / "output").read_text())
        self.assert_runner_can_clean(done)

    def test_guard_removes_what_lit_leaves_and_says_so(self):
        script = (
            'source "$GITHUB_ACTION_PATH/../lib/guard.sh"\n'
            'mkdir -p "$GITHUB_ACTION_PATH/../../concurrent_merge/__pycache__"\n'
            'touch "$GITHUB_ACTION_PATH/../../concurrent_merge/__pycache__/engine.cpython-313.pyc"\n'
        )
        env = dict(os.environ, GITHUB_ACTION_PATH=str(self.root / "actions" / "batcher"),
                   RUNNER_TEMP=str(self.runner_temp), HOME=str(self.home), GITHUB_WORKSPACE=str(self.workspace))
        done = subprocess.run(["bash", "-eo", "pipefail", "-c", script], env=env, capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("::warning title=lit wrote into its action folder::", done.stdout)
        self.assertEqual(snapshot(self.root), self.before)

    @unittest.skipUnless(AS_ROOT, "needs root, like a container job")
    def test_guard_hands_back_files_it_cannot_avoid(self):
        script = (
            'source "$GITHUB_ACTION_PATH/../lib/guard.sh"\n'
            'touch "$GITHUB_ACTION_PATH/../../concurrent_merge/__init__.py"\n'  # existing file, now root-touched
            'chown 0:0 "$GITHUB_ACTION_PATH/../../concurrent_merge/__init__.py"\n'
            'mkdir -p "$HOME/.cache/lit" "$RUNNER_TEMP/lit-work" "$GITHUB_WORKSPACE/out"\n'
            # A cache-dir kept between jobs beside the workspace, made by lit as root.
            'mkdir -p "$LIT_CACHE/objects/pack" && touch "$LIT_CACHE/objects/pack/new.pack"\n'
        )
        env = dict(os.environ, GITHUB_ACTION_PATH=str(self.root / "actions" / "batcher"),
                   RUNNER_TEMP=str(self.runner_temp), HOME=str(self.home), GITHUB_WORKSPACE=str(self.workspace),
                   LIT_CACHE=str(self.tmp / "lit-cache"))
        done = subprocess.run(["bash", "-eo", "pipefail", "-c", script], env=env, capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        foreign = [str(p) for p in self.tmp.rglob("*") if p.lstat().st_uid != RUNNER_UID]
        self.assertEqual(foreign, [])
        self.assertTrue((self.tmp / "lit-cache/objects/pack/new.pack").exists())


if __name__ == "__main__":
    unittest.main()
