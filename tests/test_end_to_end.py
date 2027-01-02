"""End to end: collect, run and land a set of concurrent PRs, as the README says lit does.

GitHub is replaced by tests/e2e_github.py (local bare repositories and a small REST
server), so everything else is real: Git, the batch engine, the test command and
the landing push. Set LIT_BIN to run the same checks against the lit binary.

The PRs, all opened against the same main:
  #1 alice  adds a file nobody else touches
  #2 bob    changes add() in calc.py
  #3 carol  changes sub() in calc.py, in the same file as #2
  #4 dave   breaks mul(): fails on its own
  #5 erin   changes add() differently from #2: a real overlap
  #6 frank  renames square() to sq() and updates its caller
  #7 grace  adds a new caller of square(): passes alone, fails with #6
  #8 heidi  adds div() after mul(), right before the square() that #6 renames
  #9 ivan   adds mod() after mul(), at the same place as #8
"""

from contextlib import closing
import json
import os
import shutil
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest.mock import patch

from e2e_github import FakeGitHub, git, lit
from test_footprint import traced
from stage_refs import StageRefs  # Include release bridges in the native end-to-end suite.

CALC = textwrap.dedent('''\
    def add(a, b):
        return a + b


    def sub(a, b):
        return a - b


    def mul(a, b):
        return a * b


    def square(x):
        return x * x
    ''')
RUN_TESTS = textwrap.dedent('''\
    import importlib, pathlib, sys
    sys.path.insert(0, ".")
    import calc
    assert calc.add(2, 3) == 5
    assert calc.sub(5, 3) == 2
    assert calc.mul(2, 3) == 6
    for f in sorted(pathlib.Path("extras").glob("[!_]*.py")):
        importlib.import_module("extras." + f.stem).check()
    ''')
TEST = ["--test", "python3", "-B", "run_tests.py"]
ADD = "def add(a, b):\n    return a + b\n"
MUL = "def mul(a, b):\n    return a * b\n"


class Scenario:
    def __init__(self, root):
        self.root = Path(root)
        self.gh = FakeGitHub(self.root)
        self.work = self.root / "work"
        self.work.mkdir()
        w = self.work
        git(w, "init", "-q", "-b", "main")
        (w / "calc.py").write_text(CALC)
        (w / "run_tests.py").write_text(RUN_TESTS)
        (w / "extras").mkdir()
        (w / "extras/__init__.py").write_text("")
        (w / "extras/base.py").write_text("import calc\n\n\ndef check():\n    assert calc.square(3) == 9\n")
        git(w, "add", ".")
        git(w, "commit", "-qm", "base")
        git(w, "push", "-q", str(self.gh.remote), "main")
        self.base = git(w, "rev-parse", "HEAD")
        self.env = self.gh.env()
        self.heads = {}

    def close(self):
        self.gh.close()

    def edit(self, path, old, new):
        p = self.work / path
        text = p.read_text()
        assert old in text, (path, old)
        p.write_text(text.replace(old, new, 1))

    def write(self, path, text):
        (self.work / path).parent.mkdir(parents=True, exist_ok=True)
        (self.work / path).write_text(text)

    def pr(self, number, author, *edits):
        git(self.work, "checkout", "-q", "-B", f"pr{number}", "main")
        for edit in edits:
            edit()
        git(self.work, "add", "-A")
        git(self.work, "commit", "-qm", f"change {number}")
        self.heads[number] = git(self.work, "rev-parse", "HEAD")
        self.gh.open_pull(number, author, self.work, f"pr{number}")

    def open_all(self):
        s = self
        s.pr(1, "alice", lambda: s.write("docs/one.md", "# One\n"))
        s.pr(2, "bob", lambda: s.edit("calc.py", ADD, 'def add(a, b):\n    """Sum."""\n    return a + b\n'))
        s.pr(3, "carol", lambda: s.edit("calc.py", "def sub(a, b):\n    return a - b\n",
                                        'def sub(a, b):\n    """Difference."""\n    return a - b\n'))
        s.pr(4, "dave", lambda: s.edit("calc.py", "return a * b", "return a * b + 1"))
        s.pr(5, "erin", lambda: s.edit("calc.py", ADD, "def add(a, b):\n    total = a + b\n    return total\n"))
        s.pr(6, "frank", lambda: s.edit("calc.py", "def square(x):", "def sq(x):"),
             lambda: s.edit("extras/base.py", "calc.square(3)", "calc.sq(3)"))
        s.pr(7, "grace", lambda: s.write("extras/cube.py",
                                         "import calc\n\n\ndef check():\n    assert calc.square(2) * 2 == 8\n"))
        s.pr(8, "heidi", lambda: s.edit("calc.py", MUL, MUL + "\n\ndef div(a, b):\n    return a / b\n"))
        s.pr(9, "ivan", lambda: s.edit("calc.py", MUL, MUL + "\n\ndef mod(a, b):\n    return a % b\n"))

    def lit(self, *args, ok=(0,)):
        proc = lit(self.root, self.env, *args)
        if proc.returncode not in ok:
            raise AssertionError(f"lit {' '.join(args)} exited {proc.returncode}\n{proc.stdout}\n{proc.stderr}")
        return proc

    def collect(self, *numbers):
        if not (self.root / "batch.git").exists():
            git(self.root, "clone", "-q", "--bare", str(self.gh.remote), "batch.git")
        self.lit("collect", self.gh.repository, "--repo", "batch.git", "--out", "queue.json",
                 "--prs", *map(str, numbers))
        return json.loads((self.root / "queue.json").read_text())

    def run(self):
        proc = self.lit("run", "queue.json", "--repo", "batch.git", "--state", "state", *TEST, ok=(0, 1))
        receipt = Path(proc.stdout.strip().splitlines()[-1])
        attempts = json.loads((receipt.parent / "attempts.json").read_text())
        return receipt, json.loads(receipt.read_text()), attempts

    def remote_main(self):
        return self.gh.ref("refs/heads/main")

    def passes(self, commit):
        """Run the suite on a fresh checkout of commit, outside lit."""
        check = Path(tempfile.mkdtemp(dir=self.root))
        git(self.root, "clone", "-q", "--shared", "--no-checkout", str(self.root / "batch.git"), str(check))
        git(check, "checkout", "-q", "--detach", commit)
        import subprocess
        return subprocess.run(["python3", "-B", "run_tests.py"], cwd=check, capture_output=True).returncode == 0


def returned(attempts):
    """PR number -> the commit it was handed back on."""
    return {a["returned"]["number"]: a["returned"]["tested_on"] for a in attempts if "returned" in a}


def pending(attempts):
    return {p["number"] for a in attempts for p in a.get("pending", ())}


class FailureAttribution(unittest.TestCase):
    def test_one_name_can_describe_independent_failures(self):
        with tempfile.TemporaryDirectory() as tmp, closing(Scenario(tmp)) as s:
            args = ["blame", "--workdir", str(s.work), "--out", "result.json"]
            for n, path in enumerate(("src/a", "lib/b", "docs/c"), 1):
                s.pr(n, "writer", lambda: s.write(path, path))
                args.extend(["--change", f"{n}={s.base}..{s.heads[n]}"])
            unit = "same.test"
            for name, reads in [
                ("a", dict(tracked=["src/a"])), ("b", dict(absent=["lib/b"])),
                ("again", dict(listings=["src"])), ("unknown", dict(incomplete=["trace lost"])),
                ("base", dict(tracked=["other"])),
                ("invalid", [dict(tracked=["src/a"])]),
            ]:
                (s.root / name).write_text(json.dumps(dict(job=name, failed_reads={unit: reads})))

            def blame(*names):
                s.lit(*args, *names)
                return json.loads((s.root / "result.json").read_text())

            single = blame("a")
            self.assertEqual(single, dict(action="eject", eject=["1"], keep=["2", "3"],
                                          bisect=[], rerun=[], suspects={unit: ["1"]}))
            self.assertEqual(blame("again", "a", "a"), single)
            both = blame("a", "b")
            self.assertEqual(both, blame("b", "a", "b"))
            self.assertEqual(both, dict(action="eject", eject=["1", "2"], keep=["3"], bisect=[],
                                        rerun=[], suspects={unit: ["1", "2"]},
                                        observations={unit: [["1"], ["2"]]}))
            self.assertEqual(blame("a", "unknown")["keep"], ["2", "3"])
            base = blame("base", "a", "base")
            self.assertEqual(base, blame("base", "a"))
            self.assertEqual(base["action"], "rerun-on-base")
            self.assertEqual(base["rerun"], [unit])
            self.assertEqual(base["eject"], [])
            self.assertEqual(base["observations"], {unit: [[], ["1"]]})
            self.assertEqual(blame("invalid", "a"), base)


class PrefixValidation(unittest.TestCase):
    """Exercise the same CLI and first-parent history in Python and Rust."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.s = Scenario(self.tmp.name)
        self.addCleanup(self.s.close)
        self.flags = ["run", "queue.json", "--repo", "batch.git", "--state", "state"]

    def submit(self, *names):
        for number, name in enumerate(names, 1):
            self.s.pr(number, "writer", lambda: self.s.write(name, name))
        self.s.collect(*range(1, len(names) + 1))

    def check(self, expression, code=0):
        command = ["python3", "-B", "-c",
                   "from pathlib import Path; present = lambda p: Path(p).exists(); "
                   f"raise SystemExit({expression})"]
        args = [*self.flags, "--check-prefixes", "--test", *command]
        done = self.s.lit(*args, ok=(code,))
        path = Path(done.stdout.strip())
        result = json.loads(path.read_text())
        self.assertNotIn("command", result)
        self.assertEqual(result["prefix_command"], command)
        attempts = json.loads(path.with_name("attempts.json").read_text())
        passed = [a for a in attempts if a["result"] == "pass"]
        commits = git(self.s.root / "batch.git", "rev-list", "--reverse", "--first-parent",
                      self.s.base + ".." + result["final"]).splitlines()
        self.assertEqual(commits, [a["candidate"] for a in passed])
        self.assertEqual(sorted(a["members"][0] for a in passed), result["tested"])
        for attempt in passed:
            self.assertEqual(len(attempt["members"]), 1)
            self.assertTrue(path.with_name(attempt["candidate"] + ".log").is_file())
        return path, result, attempts

    def test_later_repair_preserves_the_tree_and_avoids_a_bad_prefix(self):
        s = self.s
        self.submit("source", "route", "display", "filter")
        hazard = "all(map(present, ['source', 'route', 'display'])) and not present('filter')"
        path, result, attempts = self.check(hazard)
        self.assertEqual([a["members"] for a in attempts], [[1], [2], [3], [4], [3]])
        self.assertEqual(attempts[2]["result"], "fail")
        self.assertEqual(attempts[2]["deferred"]["number"], 3)
        self.assertEqual(returned(attempts), {})
        self.assertEqual(result["tested"], [1, 2, 3, 4])
        command = result["prefix_command"]
        plain = s.lit(*self.flags, "--test", *command)
        other = json.loads(Path(plain.stdout.strip()).read_text())
        self.assertNotIn("prefix_command", other)
        self.assertEqual(other["command"], command)
        repo = s.root / "batch.git"
        self.assertEqual(git(repo, "rev-parse", result["final"] + "^{tree}"),
                         git(repo, "rev-parse", other["final"] + "^{tree}"))
        self.assertIn("display", git(repo, "ls-tree", "--name-only", other["final"] + "^").splitlines())
        self.assertNotIn("filter", git(repo, "ls-tree", "--name-only", other["final"] + "^").splitlines())
        if os.environ.get("LIT_BIN"):
            parity = s.lit("parity", *self.flags, "--check-prefixes", "--test", *command)
            self.assertIn("matches between Python and Rust (exit 0)", parity.stdout)
        s.lit("land", str(path), "--repo", "batch.git")
        self.assertEqual(s.remote_main(), result["final"])

    def test_no_safe_first_step_never_tests_the_pair(self):
        self.submit("left", "right")
        path, result, attempts = self.check("present('left') != present('right')", code=1)
        self.assertEqual(result["tested"], [])
        self.assertEqual(result["final"], self.s.base)
        self.assertEqual([a["members"] for a in attempts], [[1], [2]])
        self.assertEqual(returned(attempts), {1: self.s.base, 2: self.s.base})
        self.s.lit("land", str(path), "--repo", "batch.git", ok=(2,))
        self.assertEqual(self.s.remote_main(), self.s.base)

    def test_stacked_child_waits_for_retried_parent(self):
        s = self.s
        s.pr(1, "writer", lambda: s.write("parent", "parent"))
        s.write("child", "child")
        git(s.work, "add", "child")
        git(s.work, "commit", "-qm", "stacked")
        s.gh.open_pull(2, "writer", s.work, "HEAD")
        s.pr(3, "writer", lambda: s.write("repair", "repair"))
        s.pr(4, "writer", lambda: s.write("always-bad", "bad"))
        s.collect(1, 2, 3, 4)
        _, result, attempts = self.check(
            "present('always-bad') or (present('parent') and not present('repair'))", code=1)
        self.assertEqual(result["tested"], [1, 2, 3])
        self.assertEqual(pending(attempts), {2})
        self.assertEqual([a["members"] for a in attempts if a["result"] == "pass"], [[3], [1], [2]])
        self.assertEqual(returned(attempts).keys(), {4})
        self.assertEqual(sum(a["members"] == [4] for a in attempts), 2)

    def test_interrupted_retry_produces_no_receipt(self):
        self.submit("first", "other")
        command = ("from pathlib import Path; "
                   "raise SystemExit(1 + int(Path('other').exists()) if Path('first').exists() else 0)")
        self.s.lit(*self.flags, "--check-prefixes", "--test", "python3", "-c", command, ok=(2,))
        history, = (self.s.root / "state/runs").glob("*/attempts.json")
        self.assertEqual([a["result"] for a in json.loads(history.read_text())],
                         ["fail", "pass", "interrupted"])
        self.assertFalse(history.with_name("result.json").exists())
        self.assertFalse(git(self.s.root / "batch.git", "for-each-ref", "refs/concurrent-merge/tested"))

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "native component runner")
    def test_component_receipts_each_keep_the_validation_mode(self):
        self.submit("left", "right")
        done = self.s.lit(*self.flags, "--components", "--shadow-store", "empty", "--shadow-job",
                          "suite", "--check-prefixes", *TEST)
        rows = [json.loads(Path(path).read_text()) for path in done.stdout.splitlines()]
        self.assertEqual([r["tested"] for r in rows], [[1], [2]])
        for row in rows:
            self.assertEqual(row["prefix_command"], TEST[1:])
            self.assertNotIn("command", row)

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "native race recovery")
    def test_recheck_reorders_on_a_new_base_and_preserves_mode(self):
        s = self.s
        self.submit("uses-api", "adds-api")
        path, result, _ = self.check(
            "present('new-base') and present('uses-api') and not present('adds-api')")
        git(s.work, "checkout", "-q", "main")
        s.write("new-base", "moved")
        git(s.work, "add", "new-base")
        git(s.work, "commit", "-qm", "move")
        git(s.work, "push", "-q", str(s.gh.remote), "main")
        before = s.remote_main()
        args = ["land", str(path), "--repo", "batch.git", "--recheck", *result["prefix_command"]]
        path.write_text(json.dumps(dict(result, command=result["prefix_command"])))
        self.assertIn("exactly one", s.lit(*args, ok=(2,)).stderr)
        self.assertEqual(s.remote_main(), before)
        path.write_text(json.dumps(result))
        s.lit(*args)
        landed = s.remote_main()
        self.assertEqual(git(s.gh.remote, "rev-parse", landed + "~2"), before)
        self.assertEqual(git(s.gh.remote, "rev-parse", landed + "^1^2"), s.heads[2])
        self.assertEqual(git(s.gh.remote, "rev-parse", landed + "^2"), s.heads[1])
        retry, = [p for p in (s.root / "state/runs").glob("*/result.json") if p != path]
        self.assertEqual(json.loads(retry.read_text())["prefix_command"], result["prefix_command"])

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "native race recovery")
    def test_recheck_refuses_a_green_tip_that_needs_an_untested_prefix(self):
        s = self.s
        self.submit("left", "right")
        path, result, _ = self.check("present('new-base') and present('left') != present('right')")
        git(s.work, "checkout", "-q", "main")
        s.write("new-base", "moved")
        git(s.work, "add", "new-base")
        git(s.work, "commit", "-qm", "move")
        git(s.work, "push", "-q", str(s.gh.remote), "main")
        before = s.remote_main()
        args = ["land", str(path), "--repo", "batch.git", "--recheck"]
        self.assertIn("same trusted", s.lit(*args, "true", ok=(2,)).stderr)
        self.assertIn("did not pass", s.lit(*args, *result["prefix_command"], ok=(2,)).stderr)
        self.assertEqual(s.remote_main(), before)


class EndToEnd(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.s = Scenario(self.tmp.name)
        self.addCleanup(self.tmp.cleanup)
        self.addCleanup(self.s.close)
        self.s.open_all()

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "native component runner")
    def test_component_failure_leaves_a_separate_landable_receipt(self):
        s = self.s
        s.collect(1, 4, 8)
        proc = s.lit("run", "queue.json", "--repo", "batch.git", "--state", "state",
                     "--components", "--shadow-store", "store", "--shadow-job", "suite", *TEST, ok=(1,))
        receipts = [Path(line) for line in proc.stdout.splitlines()]
        results = [(path, json.loads(path.read_text())) for path in receipts]
        healthy = next((p, r) for p, r in results if r["tested"] == [1])
        self.assertEqual(healthy[1]["snapshot"]["base"], s.base)
        self.assertEqual(healthy[1]["snapshot"]["selection"]["prs"], [1])
        self.assertTrue(any(4 in [c["number"] for c in r["snapshot"]["changes"]] and
                            4 not in r["tested"] for _, r in results))
        self.assertTrue(any(8 in r["tested"] for _, r in results))
        for path, result in results:
            if result["tested"]:
                self.assertEqual(git(s.root / "batch.git", "rev-parse",
                                     "refs/concurrent-merge/tested/" + path.parent.name), result["final"])
        s.lit("land", str(healthy[0]), "--repo", "batch.git")
        self.assertEqual(s.remote_main(), healthy[1]["final"])

    def test_lands_what_passes_together_and_hands_back_the_rest(self):
        s = self.s
        with patch.dict(s.env, LIT_PYTHON=str(s.root / "no-python")):
            snapshot = s.collect(*range(1, 10))
            receipt, result, attempts = s.run()
        self.assertEqual(snapshot["base"], s.base)
        self.assertEqual({c["number"]: c["head"] for c in snapshot["changes"]}, s.heads)

        # #1 disjoint, #2 and #3 in one file, #6 rename, #8 and #9 adding at the same spot.
        self.assertEqual(sorted(result["tested"]), [1, 2, 3, 6, 8, 9])
        back = returned(attempts)
        passing = {a["candidate"] for a in attempts if a["result"] == "pass"}
        # Each goes back with the commit it failed on top of, which itself passed.
        self.assertEqual(set(back), {4, 7})
        self.assertTrue(set(back.values()) <= passing | {s.base})
        self.assertFalse(s.passes(s.heads[4]), "#4 fails on its own")
        self.assertTrue(s.passes(s.heads[7]), "#7 passes on its own and fails only with #6")
        self.assertEqual(pending(attempts) - set(result["tested"]), {5}, "the real overlap is held")
        conflicts = [json.loads(p.read_text()) for p in (s.root / "state" / "conflicts").glob("*.json")]
        self.assertTrue(conflicts and all(c["incoming"]["number"] == 5 for c in conflicts))
        self.assertTrue(all(c["path"] == "calc.py" for c in conflicts))
        merged = git(s.root / "batch.git", "show", result["final"] + ":calc.py")
        self.assertIn("def div(a, b):", merged)
        self.assertIn("def mod(a, b):", merged)
        self.assertIn('"""Sum."""', merged)
        self.assertIn('"""Difference."""', merged)

        # The result had a passing run on its own commit, and passes again outside lit.
        self.assertIn(result["final"], passing)
        self.assertTrue(s.passes(result["final"]))
        self.assertEqual(s.remote_main(), s.base, "run leaves the target alone")

        if os.environ.get("LIT_BIN"):
            comparison = s.lit("parity", "--", "land", str(receipt), "--repo", "batch.git")
            self.assertIn("matches between Python and Rust (exit 0)", comparison.stdout)
            self.assertEqual(s.remote_main(), s.base, "parity must only push to its private remotes")
            s.env["LIT_PYTHON"] = str(s.root / "no-python")
        s.lit("land", str(receipt), "--repo", "batch.git")
        main = s.remote_main()
        self.assertEqual(main, result["final"])
        log = git(s.gh.remote, "log", "--format=%P%n%B", s.base + ".." + main)
        for n in (1, 2, 3, 6, 8, 9):
            self.assertIn(s.heads[n], log, f"PR #{n}'s own head is a parent on main")
            self.assertIn(f"Pull-Request: #{n}\n", log)
        for n in (4, 5, 7):
            self.assertNotIn(s.heads[n], git(s.gh.remote, "rev-list", main))

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "native race recovery")
    def test_landing_rechecks_every_member_on_the_new_base(self):
        s = self.s
        s.collect(1)
        receipt, _, _ = s.run()
        git(s.work, "checkout", "-q", "main")
        s.edit("calc.py", "return a * b", "return 0")
        git(s.work, "commit", "-qam", "changed dependency")
        git(s.work, "push", "-q", str(s.gh.remote), "main")
        before = s.remote_main()
        args = ["land", str(receipt), "--repo", "batch.git", "--recheck"]
        self.assertIn("same trusted", s.lit(*args, "true", ok=(2,)).stderr)
        self.assertIn("did not pass", s.lit(*args, *TEST[1:], ok=(2,)).stderr)
        self.assertEqual(s.remote_main(), before)

    @unittest.skipUnless(os.environ.get("LIT_BIN") and shutil.which("strace") and not traced(),
                         "native race recovery with traced units")
    def test_landing_reuses_a_unit_after_a_disjoint_component_lands(self):
        s = self.s
        s.collect(1, 2)
        result = s.root / "unit-receipt.json"
        command = [os.environ["LIT_BIN"], "cached-units", "--store", str(s.root / "store"),
                   "--job", "files", "--discover", "run_tests.py", "--each", "cat {}",
                   "--mode", "enforce", "--audit-rate", "0", "--ignore-env", "*", "--receipt", str(result)]
        proc = s.lit("run", "queue.json", "--repo", "batch.git", "--state", "state",
                     "--components", "--shadow-store", "shadow", "--shadow-job", "files", "--test", *command)
        first, second = proc.stdout.splitlines()
        s.lit("land", first, "--repo", "batch.git")
        winner = s.remote_main()
        result.unlink()
        s.lit("land", second, "--repo", "batch.git", "--recheck", *command)
        checked = json.loads(result.read_text())
        self.assertEqual((checked["reused"], checked["ran"]), (1, 0))
        self.assertEqual(git(s.gh.remote, "merge-base", winner, s.remote_main()), winner)
        for head in (s.heads[1], s.heads[2]):
            self.assertEqual(git(s.gh.remote, "merge-base", head, s.remote_main()), head)

    def test_land_refuses_when_main_moved_after_the_run(self):
        s = self.s
        s.collect(1, 2)
        receipt, result, _ = s.run()
        self.assertEqual(sorted(result["tested"]), [1, 2])
        git(s.work, "checkout", "-q", "main")
        s.write("other.txt", "landed meanwhile\n")
        git(s.work, "add", "-A")
        git(s.work, "commit", "-qm", "someone else landed")
        git(s.work, "push", "-q", str(s.gh.remote), "main")
        moved = s.remote_main()
        if os.environ.get("LIT_BIN"):
            proc = s.lit("parity", "land", str(receipt), "--repo", "batch.git")
            self.assertIn("matches between Python and Rust (exit 2)", proc.stdout)
        proc = s.lit("land", str(receipt), "--repo", "batch.git", ok=(2,))
        self.assertIn("collect and test again", proc.stderr)
        self.assertEqual(s.remote_main(), moved, "the remote keeps the commit that won the race")

    @unittest.skipUnless(os.name == "posix" and os.environ.get("LIT_BIN"), "requires the native binary and a Git-only PATH")
    def test_collect_run_and_land_with_only_git_on_path(self):
        s = self.s
        programs = s.root / "programs"
        programs.mkdir()
        (programs / "git").symlink_to(shutil.which("git"))
        with patch.dict(s.env, PATH=str(programs), LIT_PYTHON=str(s.root / "no-python")):
            s.collect(1, 2, 3)
            run = s.lit("run", "queue.json", "--repo", "batch.git", "--state", "state",
                        "--test", "git", "ls-files", "--error-unmatch", "calc.py")
            receipt = Path(run.stdout.strip())
            result = json.loads(receipt.read_text())
            self.assertEqual(result["tested"], [1, 2, 3])
            self.assertEqual(receipt.parent.stat().st_mode & 0o777, 0o700)
            s.lit("land", str(receipt), "--repo", "batch.git")
        self.assertEqual(s.remote_main(), result["final"])

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "requires the parity harness")
    def test_run_records_infrastructure_failure_and_shadow_observation(self):
        s = self.s
        s.collect(1, 2)
        flags = ["run", "queue.json", "--repo", "batch.git", "--state", "state"]
        for extra, expected in [(["--test", "git", "rev-parse", "--verify", "refs/heads/missing"], 2),
                                (["--shadow-store", "empty-store", "--shadow-job", "tests",
                                  "--test", "git", "diff", "--exit-code"], 0)]:
            result = s.lit("parity", *flags, *extra)
            self.assertIn(f"matches between Python and Rust (exit {expected})", result.stdout)
        s.env["LIT_PYTHON"] = str(s.root / "unavailable")
        done = s.lit(*flags, "--shadow-store", "empty-store", "--shadow-job", "tests",
                     "--test", "git", "diff", "--exit-code")
        receipt = Path(done.stdout.strip().splitlines()[-1])
        shadow = json.loads((s.root / receipt.parent / "shadow.json").read_text())
        self.assertEqual(shadow["outcome"]["passed"], [1, 2])
        self.assertEqual(shadow["decision"]["unrun"], [1, 2])

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "requires the binary parity harness")
    def test_proposes_only_the_tested_topic_and_recovers_the_draft(self):
        s = self.s
        s.collect(1, 2)
        receipt, result, _ = s.run()
        head = "lit/batch-example"
        (s.root / "notes.md").write_text("Reviewed together.\n")
        args = ["propose", str(receipt), "--repo", "batch.git", "--head", head,
                "--title", "Two reviewed changes", "--notes", "notes.md"]
        s.env["LIT_GITHUB_API"] = "auto"
        comparison = s.lit("parity", *args)
        self.assertIn("matches between Python and Rust (exit 0)", comparison.stdout)
        self.assertFalse(s.gh.drafts)
        self.assertIsNone(s.gh.ref("refs/heads/" + head))
        s.env["LIT_PYTHON"] = str(s.root / "no-python")
        first = s.lit(*args)
        self.assertEqual(first.stdout.strip(), s.gh.drafts[head]["html_url"])
        self.assertTrue(s.gh.drafts[head]["draft"])
        self.assertEqual(s.gh.drafts[head]["title"], "Two reviewed changes")
        self.assertIn(result["final"], s.gh.drafts[head]["body"])
        self.assertIn("Reviewed together.", s.gh.drafts[head]["body"])
        self.assertEqual(s.lit(*args).stdout, first.stdout)
        self.assertEqual(s.gh.calls.count(("POST", f"/repos/{s.gh.repository}/pulls")), 1)
        self.assertEqual(s.gh.ref("refs/heads/" + head), result["final"])
        self.assertEqual(s.remote_main(), s.base)

        def graphql(query, variables):
            if "createPullRequest(" in query:
                self.assertEqual(variables["base"], "main")
                self.assertEqual(variables["head"], "lit/another")
                self.assertIn(result["final"], variables["body"])
                return dict(data=dict(createPullRequest=dict(pullRequest=dict(url="local-draft-url"))))
            if "headRefName:$head" in query:
                return dict(data=dict(repository=dict(pullRequests=dict(nodes=[]))))
            if "repository(owner:$o,name:$n){id}" in query:
                return dict(data=dict(repository=dict(id="R1")))
            prs = {f"p{n}": dict(number=n, headRefOid=s.heads[n], author=dict(login="agent"),
                                  isDraft=False, state="OPEN", baseRefName="main") for n in (1, 2)}
            return dict(data=dict(repository=dict(ref=dict(target=dict(oid=s.base)), **prs)))

        s.gh.graphql = graphql
        s.env["LIT_GITHUB_API"] = "graphql"
        args[args.index(head)] = "lit/another"
        self.assertEqual(s.lit(*args).stdout.strip(), "local-draft-url")

    def test_land_refuses_a_pr_pushed_after_the_run(self):
        s = self.s
        s.collect(1, 2)
        receipt, result, _ = s.run()
        s.pr(2, "bob", lambda: s.write("late.txt", "pushed after review\n"))
        proc = s.lit("land", str(receipt), "--repo", "batch.git", ok=(2,))
        self.assertIn("collect and test again", proc.stderr)
        self.assertEqual(s.remote_main(), s.base)

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "native REST request counts")
    def test_land_by_label_reads_only_the_tested_pr_and_rechecks_its_reviews(self):
        s = self.s
        approval = dict(user=dict(login="reviewer"), state="APPROVED", commit_id=s.heads[1])
        pr = s.gh.pulls[1]
        pr.update(labels=["ready"], reviews=[approval])
        git(s.root, "init", "-q", "--bare", "batch.git")
        s.lit("collect", s.gh.repository, "--repo", "batch.git", "--out", "queue.json",
              "--label", "ready", "--min-reviews", "1")
        self.assertEqual([path for _, path in s.gh.calls if "/reviews" in path],
                         [f"/repos/{s.gh.repository}/pulls/1/reviews?per_page=100&page=1"])
        receipt, result, _ = s.run()
        self.assertEqual(result["tested"], [1])
        args = ["land", str(receipt), "--repo", "batch.git"]
        for changed in (dict(closed=True), dict(base="release"), dict(draft=True), dict(labels=[]),
                        dict(reviews=[dict(approval, commit_id=s.base)]),
                        dict(reviews=[approval, dict(approval, state="DISMISSED")])):
            with patch.dict(pr, changed):
                s.lit(*args, ok=(2,))
                self.assertEqual(s.remote_main(), s.base)
        s.gh.calls.clear()
        s.lit(*args)
        self.assertEqual(s.remote_main(), result["final"])
        self.assertEqual(s.gh.calls, [("GET", f"/repos/{s.gh.repository}/{path}") for path in (
            "git/ref/heads/main", "pulls/1", "pulls/1/reviews?per_page=100&page=1", "git/ref/heads/main")])

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "native GraphQL request batches")
    def test_named_graphql_lookup_checks_identity_and_base_across_groups(self):
        s = self.s
        s.env["LIT_GITHUB_API"] = "graphql"
        git(s.root, "init", "-q", "--bare", "batch.git")
        args = ["collect", s.gh.repository, "--repo", "batch.git", "--out", "queue.json", "--prs"]
        queries = []
        pr = dict(number=1, headRefOid=s.heads[1], author=dict(login="dev"), isDraft=False,
                  baseRefName="main", state="OPEN")

        def graphql(query, variables):
            queries.append(query)
            target = s.heads[1] if "p26:" in query else s.base
            data = dict(ref=dict(target=dict(oid=target)))
            for n in range(1, 27):
                if f"p{n}:pullRequest(number:{n})" in query:
                    data[f"p{n}"] = pr if n == 1 else dict(pr, number=n)
            return dict(data=dict(repository=data))

        s.gh.graphql = graphql
        s.lit(*args, "1", "2")
        self.assertEqual(len(queries), 1)
        self.assertNotIn("pullRequests(", queries[0])
        for changed in (dict(number=2), dict(baseRefName="release"), dict(state="MERGED")):
            with patch.dict(pr, changed):
                s.lit(*args, "1", ok=(2,))
        queries.clear()
        failed = s.lit(*args, *map(str, range(1, 27)), ok=(2,))
        self.assertIn("Target advanced", failed.stderr)
        self.assertEqual(len(queries), 2)

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "native REST request counts")
    def test_partial_receipt_keeps_all_explicit_pr_rules(self):
        s = self.s
        for n in (1, 4):
            s.gh.pulls[n]["reviews"] = [
                dict(user=dict(login="reviewer"), state="APPROVED", commit_id=s.heads[n])
            ]
        git(s.root, "init", "-q", "--bare", "batch.git")
        s.lit("collect", s.gh.repository, "--repo", "batch.git", "--out", "queue.json",
              "--prs", "1", "4", "--min-reviews", "1")
        receipt, result, _ = s.run()
        self.assertEqual(result["tested"], [1])
        s.gh.pulls[4]["reviews"].clear()
        s.gh.calls.clear()
        failed = s.lit("land", str(receipt), "--repo", "batch.git", ok=(2,))
        self.assertIn("#4", failed.stderr)
        self.assertEqual(s.remote_main(), s.base)
        self.assertEqual([path for _, path in s.gh.calls if "/reviews" in path],
                         [f"/repos/{s.gh.repository}/pulls/{n}/reviews?per_page=100&page=1" for n in (1, 4)])

    def test_authors_agree_on_the_overlap_and_it_lands(self):
        s = self.s
        s.collect(2, 5)
        _, result, attempts = s.run()
        self.assertEqual(result["tested"], [2])
        conflict = max((s.root / "state" / "conflicts").glob("*.json"), key=lambda p: p.stat().st_mtime)
        record = json.loads(conflict.read_text())
        agreed = s.root / "agreed.py"
        agreed.write_text(CALC.replace(ADD, 'def add(a, b):\n    """Sum."""\n    total = a + b\n    return total\n'))
        for who in record["authors"]:
            s.lit("agree", record["id"], who, str(agreed), "--repo", "batch.git", "--state", "state")
        receipt, result, attempts = s.run()
        self.assertEqual(sorted(result["tested"]), [2, 5])
        self.assertEqual(git(s.root / "batch.git", "show", result["final"] + ":calc.py"), agreed.read_text().rstrip("\n"))
        s.lit("land", str(receipt), "--repo", "batch.git")
        self.assertEqual(s.remote_main(), result["final"])

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "lit parity is part of the binary")
    def test_native_collect_matches_both_apis_and_queue_pagination(self):
        s = self.s
        git(s.root, "init", "-q", "--bare", "batch.git")
        args = ["collect", s.gh.repository, "--out", "snapshot.json", "--repo", "batch.git"]

        def compare(options, expected=0):
            result = s.lit("parity", "--", *args, *options)
            self.assertIn(f"matches between Python and Rust (exit {expected})", result.stdout)

        s.env["LIT_GITHUB_API"] = "auto"
        s.gh.pulls[1].update(body="Agent: alice-2", labels=["ready"], association="NONE")
        options = ["--prs", "1", "--label", "ready", "--hold-outside", "--author-pattern", "^Agent: (.+)$"]
        compare(options)
        compare([*options, "--allow-outside", "1"])
        compare(["--prs", "999"], 2)
        self.assertIn(("POST", "/graphql"), s.gh.calls)
        self.assertTrue(any(method == "GET" for method, _ in s.gh.calls))

        def page(query, variables):
            n = 2 if variables["after"] else 1
            pr = dict(number=n, headRefOid=s.heads[n], author=dict(login="agent"), body="",
                      baseRefName="main", isDraft=False, state="OPEN", authorAssociation="MEMBER",
                      labels=dict(nodes=[]), latestOpinionatedReviews=dict(nodes=[
                          dict(state="APPROVED", author=dict(login="reviewer"), commit=dict(oid=s.heads[n]))
                      ]))
            info = dict(hasNextPage=n == 1, endCursor=str(n))
            data = dict(ref=dict(target=dict(oid=s.base)))
            if "mergeQueue(" in query:
                entry = dict(state="QUEUED", headCommit=dict(oid=s.heads[n], tree=dict(oid=s.base)),
                             pullRequest=pr)
                data["mergeQueue"] = dict(entries=dict(nodes=[entry], pageInfo=info))
            else:
                data["pullRequests"] = dict(nodes=[pr], pageInfo=info)
            return dict(data=dict(repository=data))

        s.gh.graphql = page
        s.gh.calls.clear()
        compare(["--min-reviews", "1"])
        compare([])
        self.assertTrue(all(method == "POST" for method, _ in s.gh.calls))
        s.env["LIT_PYTHON"] = str(s.root / "no-python")
        s.lit(*args)
        snapshot = json.loads((s.root / "snapshot.json").read_text(encoding="utf8"))
        self.assertEqual([g["number"] for g in snapshot["groups"]], [1, 2])
        for oid in (s.base, s.heads[1], s.heads[2]):
            self.assertEqual(git(s.root / "batch.git", "rev-parse", "refs/concurrent-merge/inputs/" + oid), oid)

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "lit parity is part of the binary")
    def test_preview_matches_the_queue_anchor_and_refuses_a_changed_source(self):
        s = self.s
        git(s.root, "init", "-q", "--bare", "preview.git")
        predecessor = s.heads[1]
        tree = git(s.gh.remote, "rev-parse", predecessor + "^{tree}")
        reads = 0
        move_source = False

        def graphql(query, variables):
            nonlocal reads
            if "mergeQueue(" in query:
                entry = dict(state="AWAITING_CHECKS", headCommit=dict(oid=predecessor, tree=dict(oid=tree)),
                             pullRequest=dict(number=1, headRefOid=predecessor, author=dict(login="alice"),
                                              isDraft=False, state="OPEN", baseRefName="main"))
                queue = dict(entries=dict(nodes=[entry], pageInfo=dict(hasNextPage=False)))
                return dict(data=dict(repository=dict(ref=dict(target=dict(oid=s.base)), mergeQueue=queue)))
            reads += 1
            found = {}
            for n in (3, 6):
                oid = s.base if move_source and reads % 2 == 0 else s.heads[n]
                found[f"p{n}"] = dict(number=n, headRefOid=oid, author=dict(login=f"agent{n}"),
                                      state="OPEN", baseRefName="main", isInMergeQueue=False,
                                      isCrossRepository=False, headRepository=dict(nameWithOwner=s.gh.repository),
                                      reviewThreads=dict(nodes=[], pageInfo=dict(hasNextPage=False)))
                found[f"r{n}"] = None
            return dict(data=dict(repository=found))

        s.gh.graphql = graphql
        args = ["preview", s.gh.repository, "6", "3", "--repo", "preview.git", "--out", "prediction.json"]
        self.assertIn("matches between Python and Rust (exit 0)", s.lit("parity", *args).stdout)
        move_source = True
        self.assertIn("matches between Python and Rust (exit 2)", s.lit("parity", *args).stdout)
        move_source = False
        s.env["LIT_PYTHON"] = str(s.root / "no-python")
        prediction = json.loads(s.lit(*args).stdout)
        self.assertEqual(prediction["anchor"], predecessor)
        self.assertEqual(prediction["main"], s.base)
        self.assertNotEqual(prediction["from_main"]["tree"], prediction["from_queue"]["tree"])
        self.assertEqual(s.remote_main(), s.base)

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "lit parity is part of the binary")
    def test_parity_of_collect_and_run(self):
        """The commands this scenario drives give the same result run twice from the
        same inputs, and, once they move to Rust, the same result in Rust as in Python."""
        s = self.s
        git(s.root, "clone", "-q", "--bare", str(s.gh.remote), "batch.git")
        collect = ["collect", s.gh.repository, "--repo", "batch.git", "--out", "queue.json",
                   "--prs", *map(str, range(1, 10))]
        for args in (collect, ["run", "queue.json", "--repo", "batch.git", "--state", "state", *TEST]):
            proc = lit(s.root, s.env, "parity", "--", *args)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("match", proc.stdout)
            if args is collect:
                s.lit(*collect)



@unittest.skipUnless(os.environ.get("LIT_BIN") and shutil.which("ssh-keygen"), "native signed proof parity")
class SignedProofCLI(unittest.TestCase):
    def test_interoperable_signatures_quorum_book_and_leased_pushes(self):
        import hashlib
        import subprocess

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            work = root / "work"
            work.mkdir()
            git(work, "init", "-q", "-b", "main")
            remote = str(root / "remote.git")
            git(root, "init", "-q", "--bare", "-b", "main", remote)
            git(work, "remote", "add", "origin", remote)
            signers = work / ".lit" / "allowed_signers"
            signers.parent.mkdir()
            for who in ("one", "two"):
                subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(work / who)], check=True)
            signers.write_text("".join(f'{who} namespaces="lit-proof" {(work / (who + ".pub")).read_text()}'
                                       for who in ("one", "two")), encoding="utf8")
            git(work, "add", ".lit")
            git(work, "commit", "-qm", "trusted signers")
            commit = git(work, "rev-parse", "HEAD")
            tree = git(work, "rev-parse", "HEAD^{tree}")
            units = work / "store" / "tests" / "units"
            units.mkdir(parents=True)
            # Cross a DEFLATE block boundary. Small records can produce
            # identical bytes with compressors that diverge on real ledgers.
            tracked = {f"src/{i}.py": ["100644", hashlib.sha256(str(i).encode()).hexdigest()] for i in range(900)}
            bundle = dict(kind="lit-unit-footprints", commit=commit, tree=tree, tracked=tracked,
                          units={"tests/cafÃƒÂ©": dict(exit_code=0, incomplete=[], tracked=list(tracked), seconds=1.25)})
            (units / "pass.json").write_text(json.dumps(bundle), encoding="utf8")
            (units / "stale.json").write_text(json.dumps(dict(bundle, commit="b"*40)), encoding="utf8")

            def command(*args, code=0, compare=True):
                if compare:
                    before = git(work, "ls-remote", "origin")
                    result = lit(work, {}, "parity", "proof", *args)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn(f"(exit {code})", result.stdout)
                    self.assertEqual(git(work, "ls-remote", "origin"), before)
                result = lit(work, {"LIT_PYTHON": str(root / "no-python")}, "proof", *args)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                return result.stdout.strip()

            proof = "proof.json.gz"
            command("pack", "--store", "store", "--job", "tests", "--repository", "o/r",
                    "--image", "image", "--out", proof)
            common = ["--repository", "o/r", "--commit", commit, "--image", "image", "--signers-at", "HEAD"]
            for who in ("one", "two"):
                command("sign", proof, "--key", who)
                self.assertIn("Took 1 records", command("verify", proof, *common, "--into", "local"))
                command("verify", proof, *common, "--repository", "other/repo", "--into", "unused", code=1)
                command("verify", proof, *common, "--max-age-hours", "-1", "--into", "expired", code=1)
                command("verify", proof, *common, "--max-age-hours", "nan", "--into", "invalid", code=2)
                fingerprint = subprocess.check_output(["ssh-keygen", "-lf", str(work / (who + ".pub"))], text=True).split()[1]
                (work / "revoked").write_text(fingerprint)
                command("verify", proof, *common, "--revoked", "revoked", "--into", "revoked-store", code=1)
                reference = command("push", proof, "--remote", "origin")
                self.assertIn(commit, reference)
                self.assertEqual(command("push", proof, "--remote", "origin"), reference)
                if who == "one":
                    command("take", "--remote", "origin", *common, "--quorum", "2", "--into", "waiting")
                    self.assertFalse((work / "waiting/tests/units").exists())
            sig = work / (proof + ".sig")
            signed = sig.read_bytes()
            command("sign", proof, "--key", "missing-key", code=2)
            self.assertEqual(sig.read_bytes(), signed)
            self.assertIn("Took 1 tests files", command("take", "--remote", "origin", *common, "--quorum", "2", "--into", "verified"))
            index = json.loads((work / "verified/tests/proof-signers.json").read_text())
            self.assertEqual(index, {"tests/cafÃƒÂ©": ["one", "two"]})
            (work / "reset.json").write_text(json.dumps(dict(kind="lit-audit-book", signers={
                "one": {"reset": "2099-01-01T00:00:00+00:00"}})))
            command("take", "--remote", "origin", *common, "--quorum", "2", "--audit-book", "reset.json", "--into", "after-reset")
            self.assertFalse((work / "after-reset/tests/units").exists())
            command("book-pull", "book.json", "--remote", "origin")
            command("book-push", "book.json", "--remote", "origin")
            command("book-pull", "fresh.json", "--remote", "origin")
            self.assertEqual(json.loads((work / "book.json").read_text()), json.loads((work / "fresh.json").read_text()))
            original = (work / proof).read_bytes()
            (work / proof).write_bytes(original + b"changed")
            self.assertIn("signature does not match", command("verify", proof, *common, "--into", "bad", code=1))
            self.assertFalse((work / "bad").exists())

            # The signed job owns one table shared by several unit records.
            # Check both engines, including the case where all votes are held.
            job = work / "store" / "frontend"
            (job / "units").mkdir(parents=True)
            (job / "symbols").mkdir()
            oid = "d" * 40
            table = {"render": "fixture"}
            (job / "symbols" / f"{oid}.json").write_text(json.dumps(table))
            for name in ("a", "b", "c"):
                unit = dict(exit_code=0, incomplete=[], tracked=["lib.ts"], symbols={"lib.ts": ["render"]})
                row = dict(bundle, tracked={"lib.ts": ["100644", oid]}, units={name: unit})
                (job / "units" / f"{name}.json").write_text(json.dumps(row))
            archive = "frontend.json.gz"
            command("pack", "--store", "store", "--job", "frontend", "--repository", "o/r",
                    "--image", "image", "--out", archive)
            for who in ("one", "two"):
                command("sign", archive, "--key", who)
                command("push", archive, "--remote", "origin")
            command("take", "--remote", "origin", *common, "--quorum", "3", "--into", "held")
            self.assertFalse((work / "held/frontend").exists())
            command("take", "--remote", "origin", *common, "--quorum", "2", "--into", "combined")
            dest = work / "combined/frontend"
            self.assertEqual(json.loads((dest / "symbols" / f"{oid}.json").read_text()), table)
            self.assertEqual(len(list((dest / "units").glob("*.json"))), 3)
            self.assertEqual(json.loads((dest / "proof-signers.json").read_text()),
                             {name: ["one", "two"] for name in ("a", "b", "c")})

            # Both forms of listing agree on the child names. Different
            # children must stay separate even under the same directory.
            directory = work / "store" / "directories" / "units"
            directory.mkdir(parents=True)
            for who in ("one", "two", "inconsistent"):
                for name in ("mixed", "changed", "unchecked", "different-kinds", "legacy-kinds"):
                    children = ["cafÃƒÂ©", who if name == "changed" else "lib"]
                    digest = hashlib.sha256("\0".join(children).encode()).hexdigest()
                    listings = ["src"] if (name, who) == ("mixed", "one") else {"src": digest}
                    unit = dict(exit_code=0, incomplete=[], tracked=[], listings=listings)
                    # Equal names cannot pool votes across a kind change or
                    # when one reporter never recorded the kinds.
                    if name == "different-kinds":
                        unit["listing_kinds"] = {"src": "fd" if who == "one" else "fl"}
                    if name == "legacy-kinds" and who == "one":
                        unit["listing_kinds"] = {"src": "ff"}
                    if who == "inconsistent":
                        children.pop()
                    row = dict(bundle, tracked={}, units={name: unit}, listing_children={"src": children})
                    # The same inputs cannot make an unchecked vote count
                    # toward a checked quorum, regardless of signer order.
                    if name == "unchecked":
                        row["in_place"] = True
                        if who == "two":
                            row["index_checked"] = True
                    (directory / f"{name}.json").write_text(json.dumps(row))
                archive = f"directories-{who}.json.gz"
                command("pack", "--store", "store", "--job", "directories", "--repository", "o/r",
                        "--image", "image", "--out", archive)
                if who == "inconsistent":
                    command("sign", archive, "--key", "one")
                    error = command("verify", archive, *common, "--into", "invalid-listing", code=1)
                    self.assertIn("Invalid directory listing", error)
                    self.assertFalse((work / "invalid-listing").exists())
                else:
                    command("sign", archive, "--key", who)
                    command("push", archive, "--remote", "origin")
            command("take", "--remote", "origin", *common, "--quorum", "2", "--into", "agreed")
            dest = work / "agreed/directories"
            self.assertEqual(json.loads((dest / "proof-signers.json").read_text()), {"mixed": ["one", "two"]})
            self.assertEqual(len(list((dest / "units").glob("*.json"))), 1)


class FootprintSelectionCLI(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        git(self.repo, "init", "-q", "-b", "main")
        (self.repo / "src").mkdir()
        (self.repo / "src/a.ts").write_text("pass")
        (self.repo / "tests").mkdir()
        for name in ("one", "two", "three"):
            (self.repo / "tests" / name).write_text(name)
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-qm", "recorded")
        self.base = git(self.repo, "rev-parse", "HEAD")
        self.tracked = {"src/a.ts": ["100644", git(self.repo, "rev-parse", "HEAD:src/a.ts")]}
        self.unit = dict(exit_code=0, seconds=1.25, incomplete=[], network=[], reads_git_metadata=False,
                         directories=["src"], absent=["src/a.tsx"], listings={}, untracked={}, external={})

    def command(self, *args, code=0):
        if os.environ.get("LIT_BIN"):
            pair = lit(self.root, {}, "parity", *args)
            self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
            self.assertIn(f"(exit {code})", pair.stdout)
        proc = lit(self.root, {"LIT_PYTHON": str(self.root / "unavailable")}, *args)
        self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
        return json.loads(proc.stdout) if code != 2 else proc.stderr

    def test_worktree_visibility_covers_paths_outside_the_requested_units(self):
        (self.root / "units").write_text("tests/one\n")
        args = ["cached-units", "--workdir", "repo", "--job", "check", "--store", "cache",
                "--units-file", "units", "--each", "sh {}", "--mode", "plan", "--receipt", "pick.json"]

        def plan(ok):
            out = self.root / "pick.json"
            out.unlink(missing_ok=True)
            result = lit(self.root, {}, *args)
            if ok:
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(out.read_text())["units"], 1)
            else:
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("full checkout", result.stderr)
                self.assertFalse(out.exists())

        plan(True)
        git(self.repo, "sparse-checkout", "set", "--cone", "tests")
        self.assertFalse((self.repo / "src/a.ts").exists())
        self.assertEqual(git(self.repo, "status", "--porcelain"), "")
        plan(False)
        git(self.repo, "sparse-checkout", "reapply", "--sparse-index")
        plan(False)
        git(self.repo, "sparse-checkout", "disable")
        plan(True)
        git(self.repo, "update-index", "--assume-unchanged", "src/a.ts")
        (self.repo / "src/a.ts").write_text("fail")
        self.assertEqual(git(self.repo, "status", "--porcelain"), "")
        plan(False)
        git(self.repo, "update-index", "--no-assume-unchanged", "src/a.ts")
        git(self.repo, "restore", "src/a.ts")
        plan(True)

    def test_legacy_checkout_evidence_in_job_and_unit_predictions(self):
        common = dict(version=1, commit=self.base, command=["sh", "test"], tracked=self.tracked,
                      environment={}, ignored_environment=[], external={})
        for flags, reusable in (({}, False), ({"in_place": False}, True), ({"in_place": True}, False),
                                ({"in_place": True, "index_checked": "yes"}, False),
                                ({"in_place": True, "index_checked": True}, True)):
            with self.subTest(flags=flags):
                job = dict(self.unit, kind="lit-job-footprint", **common, **flags)
                path = self.root / "record.json"
                path.write_text(json.dumps(job))
                row, = self.command("reuse", "record.json", "--repo", "repo", "--candidate", self.base,
                                    code=0 if reusable else 1)
                self.assertEqual(row["verdict"], "reusable" if reusable else "run")
                unit = dict(self.unit, tracked=list(self.tracked), external=[])
                bundle = dict(kind="lit-unit-footprints", units={"one": unit}, **common, **flags)
                path.write_text(json.dumps(bundle))
                self.command("select", "record.json", "--workdir", "repo", "--out", "plan.json")
                plan = json.loads((self.root / "plan.json").read_text())
                self.assertEqual(plan["reusable"], ["one"] if reusable else [])
                if not reusable:
                    self.assertEqual(row["reasons"], [{"kind": "unchecked_index"}])
                    self.assertEqual(plan["reasons"]["one"], row["reasons"])

    def test_reuse_verifies_the_actual_checkout_and_scores_unsound_predictions(self):
        manifest = dict(self.unit, kind="lit-job-footprint", version=1, in_place=False, commit=self.base,
                        tracked=self.tracked, command=["sh", "-c", 'test "$(cat src/a.ts)" = pass'],
                        ignored_environment=["*"], environment={})
        def write(**updates):
            (self.root / "record.json").write_text(json.dumps(dict(manifest, **updates)))
        write()
        (self.repo / "src/a.ts").write_text("fail")
        (self.repo / "src/a.tsx").write_text("new")
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-qm", "changed inputs")
        args = ["reuse", "record.json", "--repo", "repo", "--candidate", self.base, "HEAD",
                "--environment", "--host", "--out", "out/result.json"]
        passed, changed = self.command(*args, code=1)
        self.assertEqual(passed["checked"], ["checkout", "environment", "host"])
        self.assertEqual(changed["reasons"], [{"kind": "changed", "path": "src/a.ts"},
                                               {"kind": "appeared", "path": "src/a.tsx"}])
        self.assertEqual(json.loads((self.root / "out/result.json").read_text()), [passed, changed])
        import hashlib
        feature = "ZZ_LIT_FOOTPRINT_FEATURE"
        write(ignored_environment=["[!Z]*", *(k for k in os.environ if k.startswith("Z") and k != feature)],
              environment={feature: hashlib.sha256(b"on").hexdigest()})
        with patch.dict(os.environ, {feature: "on"}):
            self.assertEqual(self.command(*args, code=1)[0]["verdict"], "reusable")
        with patch.dict(os.environ, {feature: "off"}):
            self.assertEqual(self.command(*args, code=1)[0]["reasons"], [{"kind": "environment", "name": feature}])
        write(network=["AF_INET"], incomplete=["lost observation"], git_static={".git": "dir"},
              reads_git_metadata=True, git_metadata=[".git/HEAD"], untracked={"build/input": "absent"},
              external={"/etc/hosts": "wrong", str(self.root / "missing"): "wrong"})
        changed = self.command(*args, code=1)[1]
        self.assertEqual([r["kind"] for r in changed["reasons"]],
                         ["incomplete", "network", "revision", "revision", "changed", "appeared", "untracked", "host"])
        write(network=["AF_INET"])
        self.assertEqual(self.command(*args, "--allow-network", code=1)[0]["verdict"], "reusable")
        if shutil.which("strace") and not traced():
            write()
            passed, changed = self.command(*args, "--verify")
            self.assertEqual([passed["actual_exit_code"], changed["actual_exit_code"]], [0, 1])
            write(tracked={}, absent=[])
            changed = self.command(*args, "--verify", code=1)[1]
            self.assertFalse(changed["sound"])
            self.assertEqual(changed["verdict"], "reusable")

    def test_selects_new_changed_failed_and_legacy_name_lookups(self):
        import hashlib
        digest = lambda b: hashlib.sha256(b).hexdigest()
        unit = dict(self.unit, tracked=list(self.tracked), external=[], listings={"src": digest(b"a.ts")},
                    listing_keys={"src": ["a", "a.ts"]}, untracked={"deps/lock": digest(b"dep")})
        bundle = dict(kind="lit-unit-footprints", version=1, in_place=False, commit=self.base, command=["sh", "tests"],
                      units={"one": unit, "two": dict(unit, exit_code=2), "gone": unit},
                      tracked=self.tracked, external={}, environment={}, ignored_environment=["*"],
                      listing_children={"src": ["a.ts"]})
        def write():
            (self.root / "bundle.json").write_text(json.dumps(bundle))
        write()
        (self.repo / "deps").mkdir()
        (self.repo / "deps/lock").write_text("dep")
        (self.repo / "src/a.test.ts").write_text("irrelevant")
        args = ["select", "bundle.json", "--workdir", "repo", "--listings", "names",
                "--discover", "tests/[!x]*", "--strip", "tests/", "--host", "--environment",
                "--out", "result.json", "--list", "list.txt"]
        def select(*extra):
            summary = self.command(*args, *extra)
            result = json.loads((self.root / "result.json").read_text())
            self.assertEqual(summary["run"], len(result["run"]))
            self.assertEqual((self.root / "list.txt").read_text().splitlines(), result["run"])
            return result
        picked = select()
        self.assertEqual(picked["run"], ["three", "two"])
        self.assertEqual(picked["reusable"], ["one"])
        self.assertEqual(picked["seconds_recorded_reusable"], 1.2)
        self.assertEqual(select("--listings", "exact")["reasons"]["one"], [{"kind": "listing", "path": "src"}])
        unit.pop("listing_keys")
        unit["listing_lookups"] = {"src": ["a"]}
        write()
        self.assertEqual(select()["run"], ["one", "three", "two"])
        (self.repo / "deps/lock").write_text("changed")
        self.assertIn({"kind": "changed", "path": "deps/lock"}, select()["reasons"]["one"])
        (self.repo / "src/a.ts").write_text("dirty")
        self.assertIn("Tracked files differ", self.command(*args, code=2))


@unittest.skipUnless(shutil.which("strace") and not traced(), "syscall recording needs an available tracer")
class FootprintRecordingCLI(unittest.TestCase):
    def test_sparse_checkout_cannot_reuse_or_publish_a_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            git(root, "init", "-q", "-b", "main", "repo")
            (repo / "lib").mkdir()
            (repo / "lib/input").write_text("present")
            (repo / "case.test").write_text("test -f lib/input || exit 7\n")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "one dependency outside the test directory")
            commit = git(repo, "rev-parse", "HEAD")
            out = root / "result.json"

            def run(command, *options, mode="enforce", store="store", code=0):
                out.unlink(missing_ok=True)
                tail = (["--test", "sh", "case.test"] if command == "cached-run"
                        else ["--each", "sh {}", "--discover", "*.test"])
                result = lit(root, {}, command, "--workdir", "repo", "--store", store, "--job", command,
                             "--mode", mode, "--audit-rate", "0", "--log", "log", "--receipt", out.name,
                             *options, *tail)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                if code:
                    self.assertIn("full checkout", result.stderr)
                    self.assertFalse(out.exists())
                    return
                return json.loads(out.read_text())

            job, units = "cached-run", "cached-units"
            self.assertEqual(run(job)["decision"], "ran")
            self.assertEqual(run(units, mode="shadow")["ran"], 1)
            self.assertEqual(run(job)["decision"], "reused")
            self.assertEqual(run(units)["reused"], 1)
            git(repo, "sparse-checkout", "set", "--cone", "other")
            self.assertEqual(git(repo, "status", "--porcelain"), "")
            self.assertFalse((repo / "lib/input").exists())
            # The job fallback runs the real command. Unit planning must stop.
            run(job, code=7)
            run(units, code=2)
            run(units, "--batch", "sh {}", code=2)
            run(units, mode="shadow", store="empty", code=2)
            self.assertFalse(list((root / "empty/cached-units/units").glob("*.json")))
            git(repo, "sparse-checkout", "disable")
            self.assertEqual(git(repo, "rev-parse", "HEAD"), commit)
            self.assertEqual(run(job)["decision"], "reused")
            self.assertEqual(run(units)["reused"], 1)

            # Model an upgrade by removing just the new field from genuine records.
            for name, folder in ((job, "footprints"), (units, "units")):
                record, = (root / "store" / name / folder).glob("*.json")
                old = json.loads(record.read_text())
                self.assertIs(old["in_place"], True)
                self.assertIs(old.pop("index_checked"), True)
                record.write_text(json.dumps(old))
            plan = run(units, "--affected-by", commit, mode="plan")
            self.assertEqual(plan["first_reasons"], {"unchecked_index": 1})
            self.assertEqual(plan["affected"], {"case.test": [{"kind": "unchecked_index"}]})
            proof = run(units, "--proof-store", "store", store="new")
            self.assertEqual((proof["ran"], proof["reusable_by_proof"]), (1, 0))
            self.assertEqual(run(job)["decision"], "ran")
            self.assertEqual(run(units)["ran"], 1)
            self.assertEqual(run(job)["decision"], "reused")
            self.assertEqual(run(units)["reused"], 1)

    def test_invalid_audit_rates_stop_before_a_job_or_cache_write(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main")
            (root / "fixture.test").write_text("echo ran > ran\\n")
            git(root, "add", ".")
            git(root, "commit", "-qm", "fixture")
            commands = {
                "cached-run": ["--test", "sh", "fixture.test"],
                "cached-units": ["--each", "sh {}", "--discover", "*.test"],
                "dotnet-units": ["--tests-dll", "fixture.dll", "--run", "runner {filter}"],
            }
            for command, tail in commands.items():
                for rate in ("NaN", "inf", "1e999", "1.01", "-0.5"):
                    with self.subTest(command=command, rate=rate):
                        result = lit(root, {}, command, "--mode", "enforce", "--store", "store",
                                     "--job", "sample", "--audit-rate", rate, "--log", "job.log",
                                     "--receipt", "result.json", *tail)
                        self.assertEqual(result.returncode, 2, result.stderr)
                        self.assertIn("--audit-rate", result.stderr)
                        for path in ("store", "ran", "result.json", "job.log"):
                            self.assertFalse((root / path).exists(), path)

    def test_retracting_an_environment_exclusion_requires_new_evidence(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ):
            root = Path(tmp)
            repo = root / "repo"
            git(root, "init", "-q", "-b", "main", "repo")
            flag = "LIT_POLICY_FIXTURE"
            os.environ.pop(flag, None)
            (repo / "case.test").write_text('test "$LIT_POLICY_FIXTURE" = enabled || exit 7\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "synthetic environment input")

            def run(command, *options, enabled=True, code=0, mode="enforce", store="store"):
                args = (["--test", "sh", "case.test"] if command == "cached-run"
                        else ["--each", "sh {}", "--discover", "*.test"])
                result = lit(root, {flag: "enabled"} if enabled else {}, command, "--workdir", "repo",
                             "--store", store, "--job", command, "--mode", mode, "--audit-rate", "0",
                             "--receipt", "receipt.json", *options, *args)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                return json.loads((root / "receipt.json").read_text())

            old = ["--ignore-env", "LIT_POLICY_*"]
            narrow = ["--ignore-env", "LIT_POLICY_?"]
            for command in ("cached-run", "cached-units"):
                with self.subTest(command=command):
                    run(command, *old)
                    hit = run(command, *old)
                    if command == "cached-run":
                        self.assertEqual(hit["decision"], "reused")
                    else:
                        self.assertEqual(hit["reused"], 1)
                    # No matching name remains to compare. A check of today's
                    # variables alone would silently skip the failing command.
                    if command == "cached-units":
                        plan = run(command, *narrow, enabled=False, mode="plan")
                        self.assertEqual(plan["first_reasons"], {"environment_policy": 1})
                        self.assertEqual(plan["ran"], 0)
                        proof = run(command, "--proof-store", "store", store="other", enabled=False, code=1)
                        self.assertEqual(proof["failed"], ["case.test"])
                        self.assertEqual(proof["reusable_by_proof"], 0)
                    # Whole jobs preserve the command status. Units aggregate failures.
                    failure = 7 if command == "cached-run" else 1
                    run(command, *narrow, enabled=False, code=failure)
                    run(command, enabled=False, code=failure)
                    fresh = run(command)
                    hit = run(command)
                    if command == "cached-run":
                        self.assertEqual((fresh["decision"], hit["decision"]), ("ran", "reused"))
                    else:
                        self.assertEqual((fresh["ran"], hit["reused"]), (1, 1))

    def test_strict_environment_rechecks_default_omissions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "repo")
            (root / "repo/run.test").write_text('test "$GITHUB_RUN_ID" = 123 || exit 7\n')
            git(root / "repo", "add", ".")
            git(root / "repo", "commit", "-qm", "synthetic run id")
            for command, args in [("cached-run", ["--test", "sh", "run.test"]),
                                  ("cached-units", ["--discover", "*.test", "--each", "sh {}"])]:
                with self.subTest(command=command):
                    flags = [command, "--workdir", "repo", "--store", "cache", "--job", command,
                             "--mode", "enforce", "--audit-rate", "0", "--receipt", "receipt.json"]
                    first = lit(root, {"GITHUB_RUN_ID": "123"}, *flags, *args)
                    self.assertEqual(first.returncode, 0, first.stderr)
                    second = lit(root, {"GITHUB_RUN_ID": "456"}, *flags, "--strict-env", *args)
                    self.assertEqual(second.returncode, 7 if command == "cached-run" else 1,
                                     second.stdout + second.stderr)
                    receipt = json.loads((root / "receipt.json").read_text())
                    if command == "cached-run":
                        self.assertIsNone(receipt["prior"])
                    else:
                        self.assertEqual(receipt["first_reasons"], {"environment_policy": 1})

    def test_directory_entry_kinds_are_inputs_without_opening_the_children(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "work"
            git(root, "init", "-q", "-b", "main", "work")
            items = repo / "items"
            items.mkdir()
            path = items / "sample"
            path.write_text("data")
            (repo / "worker.py").write_text(textwrap.dedent("""\
                import os, sys
                if sys.argv[1] == "scan":
                    with os.scandir("items") as entries:
                        if any(e.is_dir(follow_symlinks=False) or e.is_symlink() for e in entries):
                            sys.exit(8)
                """))
            (root / "units").write_text("scan\ncontrol\n")

            def commit(message):
                git(repo, "add", ".")
                git(repo, "commit", "-qm", message)
                return git(repo, "rev-parse", "HEAD")

            def check(*args, mode="enforce", code=0):
                result = lit(root, {}, "cached-units", "--workdir", "work", "--job", "test",
                             "--units-file", "units", "--each", "python3 -IB worker.py {}",
                             "--mode", mode, "--audit-rate", "0", "--store", "store",
                             "--log", "log", "--receipt", "result", *args)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                return json.loads((root / "result").read_text())

            commit("file")
            self.assertEqual(check()["ran"], 2)
            path.write_text("new contents")
            base = commit("still a file")
            self.assertEqual(check("--listings", "exact")["reused"], 2)
            path.unlink()
            path.mkdir()
            (path / "child").write_text("nested")
            commit("directory")
            for style in ("exact", "names"):
                row = check("--listings", style, code=1)
                self.assertEqual((row["ran"], row["failed"]), (1, ["scan"]))
                self.assertEqual(row["decisions"]["scan"]["reasons"], [{"kind": "listing", "path": "items"}])
            (path / "child").unlink()
            path.rmdir()
            path.symlink_to("../worker.py")
            commit("link")
            self.assertEqual(set(check("--affected-by", base, mode="plan")["affected"]), {"scan"})
            self.assertEqual(check(code=1)["failed"], ["scan"])
            # A new name sorting before sample must not hide a changed kind.
            (items / "aaa").write_text("data")
            commit("shifted")
            self.assertEqual(check(code=1)["failed"], ["scan"])
            path.unlink()
            path.write_text("data")
            commit("only an unrelated name differs")
            self.assertEqual(check()["reused"], 2)
            # Git lists an untracked link and an untracked file under the same name.
            loose = items / "loose"
            loose.write_text("data")
            self.assertEqual(check(mode="shadow")["ran"], 2)
            self.assertEqual(check()["reused"], 2)
            loose.unlink()
            loose.symlink_to("sample")
            self.assertEqual(check(code=1)["failed"], ["scan"])

            # The worker itself replaces a symlink after seeing it. Saving
            # the kind observed after the run would predict a false pass.
            (repo / "worker.py").write_text(textwrap.dedent("""\
                import os, sys
                if sys.argv[1] == "scan":
                    with os.scandir("items") as entries:
                        if not any(e.is_symlink() for e in entries):
                            sys.exit(8)
                    os.unlink("items/loose")
                    open("items/loose", "w").close()
                """))
            git(repo, "add", "worker.py")
            git(repo, "commit", "-qm", "replace an untracked link")
            self.assertIn("scan", check()["unrecorded"])
            self.assertEqual(check(code=1)["failed"], ["scan"])

    def test_cached_unit_invocation_changes_must_run_even_on_a_warm_store(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            (repo / "second").mkdir(parents=True)
            git(repo, "init", "-q", "-b", "main")
            (repo / "a.test").write_text('test "$#" = 1 && test "$1" = "two words"\n')
            (repo / "second/a.test").write_text("exit 1\n")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "distinct selectors and working directories")
            (root / "units").write_text("a.test\n")

            def run(each, *options, store="store", code=0, mode="enforce", audit="0"):
                proc = lit(root, {}, "cached-units", "--workdir", "repo", "--job", "tests",
                           "--each", each, "--store", store, "--units-file", "units", "--mode", mode,
                           "--audit-rate", audit, "--log", "unit.log", "--receipt", "result.json", *options)
                self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
                return json.loads((root / "result.json").read_text())

            original = "sh {} 'two words'"
            self.assertEqual(run(original)["ran"], 1)
            self.assertEqual(run('sh   {} "two words"')["reused"], 1)
            self.assertEqual(run(original, "--proof-store", "store", store="fresh")["reused"], 1)
            audited = run(original, audit="1")
            self.assertEqual((audited["audited"], audited["ran"], audited["reused"]), (1, 1, 0))
            for each, opts in [("sh {} two words", []), (original, ["--cwd", "second"]),
                               ("sh {} another-value", []), ("sh {} 'two words' ''", [])]:
                with self.subTest(each=each, options=opts):
                    plan = run(each, *opts, mode="plan")
                    self.assertEqual(plan["first_reasons"], {"invocation": 1})
                    self.assertEqual(plan["ran"], 0)
                    self.assertNotIn("another-value", json.dumps(plan))
                    for store in ("store", "fresh"):
                        result = run(each, *opts, "--proof-store", "store", store=store, code=1)
                        self.assertEqual(result["failed"], ["a.test"])
                        self.assertEqual((result["ran"], result["reused"]), (1, 0))
            self.assertEqual(run(original)["reused"], 1)
            batched = run("sh {} changed", "--batch", "sh {} changed", code=1)
            self.assertEqual(batched["failed"], ["a.test"])
            self.assertTrue(batched["batch"]["traced_after"])

    def test_cached_unit_invocation_requires_evidence_for_generated_coverage_positions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            (repo / "a.test").write_text("exit 0\n")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "unit coverage arguments")

            def run(each="sh {} {lcov}", mode="plan"):
                proc = lit(root, {}, "cached-units", "--workdir", "repo", "--job", "tests",
                           "--each", each, "--store", "store", "--discover", "*.test", "--mode", mode,
                           "--symbols", "*.ts", "--log", "unit.log", "--receipt", "result.json")
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                return json.loads((root / "result.json").read_text())

            self.assertEqual(run(mode="shadow")["ran"], 1)
            self.assertEqual(run()["reusable"], ["a.test"])
            record, = (root / "store/tests/units").glob("*.json")
            original = json.loads(record.read_text())
            self.assertEqual(original["lcov_slots"], [4])
            self.assertEqual(run("sh {} --coverage --coverage-reporter=lcov --coverage-dir=literal")["reusable"], [])
            self.assertEqual(run("sh {}")["reusable"], [])
            for delta in ({"each": None}, {"cwd": None}, {"command": ["other"]}, {"lcov_slots": [2]},
                          {"lcov_slots": [4, 4]}, {"lcov_slots": [True]}, {"lcov_slots": [-1]},
                          {"lcov_slots": [99]}, {"each": {"a.test": ["sh", "a.test", "--coverage",
                                                                    "--coverage-reporter=lcov", "--other"]}}):
                with self.subTest(changed=list(delta)):
                    record.write_text(json.dumps(dict(original, **delta)))
                    self.assertEqual(run()["first_reasons"], {"invocation": 1})
            del original["lcov_slots"]
            record.write_text(json.dumps(original))
            self.assertEqual(run()["reusable"], [])
            self.assertEqual(run(mode="enforce")["ran"], 1)
            self.assertEqual(run()["reusable"], ["a.test"])

    def test_cached_units_prediction_is_independent_of_audit_execution(self):
        from concurrent_merge.unit_store import unit_path

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "work")
            work = root / "work"
            for name in ("a.test", "b.test", "changed.test"):
                (work / name).write_text("sleep 0.1\n")
            git(work, "add", ".")
            git(work, "commit", "-qm", "seed three units")

            def run(store, mode, *options):
                result = lit(root, {}, "cached-units", "--store", store, "--job", "tests",
                             "--workdir", "work", "--each", "sh {}", "--discover", "*.test",
                             "--mode", mode, "--log", "output", "--receipt", "receipt.json", *options)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                return json.loads((root / "receipt.json").read_text())

            self.assertEqual(run("initial", "shadow")["ran"], 3)
            for name, seconds in (("a.test", 80), ("b.test", 7.5), ("changed.test", 900)):
                path = unit_path(root / "initial" / "tests", name)
                record = json.loads(path.read_text())
                record["units"][name]["seconds"] = seconds
                path.write_text(json.dumps(record))
            (work / "changed.test").write_text("exit 0\n")
            git(work, "commit", "-qam", "invalidate the most expensive unit")
            plan = run("initial", "plan")
            self.assertEqual(plan["seconds_predicted_reusable"], 87.5)
            for store, mode, options in (
                ("traced", "enforce", ()),
                ("batch", "enforce", ("--batch", "true {}")),
                ("retry", "enforce", ("--batch", "false {}")),
                ("audit-left", "enforce", ("--shard", "1/2")),
                ("audit-right", "enforce", ("--shard", "2/2")),
                ("left", "shadow", ("--shard", "1/2")),
                ("right", "shadow", ("--shard", "2/2")),
            ):
                with self.subTest(store=store):
                    # Start each worker with exactly the same prediction inputs.
                    shutil.copytree(root / "initial", root / store)
                    row = run(store, mode, "--audit-rate", "1", *options)
                    self.assertEqual(row["predicted_reusable"], 2)
                    self.assertEqual(row["reused"], 0)
                    if mode == "enforce" and "--shard" not in options:
                        self.assertEqual((row["ran"], row["audited"]), (3, 2))
                    self.assertEqual(row["seconds_predicted_reusable"], plan["seconds_predicted_reusable"])

            # A full shadow run still scores the prediction against observed timings.
            shadow = run("initial", "shadow")
            measured = 0
            for name in ("a.test", "b.test"):
                path = unit_path(root / "initial" / "tests", name)
                measured += json.loads(path.read_text())["units"][name]["seconds"]
            self.assertEqual(shadow["seconds_predicted_reusable"], round(measured, 1))

    def test_independent_stores_keep_one_owner_and_the_original_audit_draws(self):
        from concurrent_merge.shards import machine_units
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "work")
            work = root / "work"
            names = [f"{i:02}.test" for i in range(12)]
            groups = [names[1::2][::-1], names[::2], []]
            (root / "groups").write_text(json.dumps(groups))
            for name in names:
                (work / name).write_text("exit 0\n")
            git(work, "add", ".")
            git(work, "commit", "-qm", "independent stores")

            def run(store, worker, *args, mode="enforce"):
                result = lit(root, {}, "cached-units", "--store", store, "--job", "tests",
                             "--workdir", "work", "--each", "sh {}", "--discover", "*.test",
                             "--mode", mode, "--audit-rate", "0.5", "--shard-run", "example",
                             "--shard", worker, "--receipt", "receipt", "--log", "output", *args)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                return json.loads((root / "receipt").read_text())

            run("warm", "1/1", mode="shadow")
            # A miss must occupy its original draw, even on a single-worker host.
            (work / names[1]).write_text("echo changed\n")
            git(work, "commit", "-qam", "one updated unit")
            for store in ("global", "left", "right"):
                shutil.copytree(root / "warm", root / store)
            baseline = [run("global", f"{i}/2") for i in (1, 2)]
            expected = sorted(n for row in baseline for n in row["shard_executed"])
            self.assertIn(names[1], expected)
            self.assertEqual(baseline[0]["predicted_reusable"], len(names) - 1)
            executed = []
            for i, (store, workers) in enumerate([("left", 1), ("right", 3), ("empty", 1)], 1):
                part = f"{i}/3"
                rows = [run(store, f"{k}/{workers}", "--partition", part, "--partition-file", "groups")
                        for k in range(1, workers + 1)]
                owned, digest = machine_units(names, groups, (i, 3))
                accounted = []
                for row in rows:
                    self.assertEqual((row["population"], row["units"]), (len(names), len(owned)))
                    self.assertEqual((row["partition"], row["partition_plan"]), (part, digest))
                    executed.extend(row["shard_executed"])
                    accounted.extend(row["shard_executed"] + row["shard_skipped"])
                self.assertEqual(sorted(accounted), owned)
            self.assertEqual(sorted(executed), expected)
            # A cold replacement may run more, but can never take a peer's unit.
            cold = run("cold", "1/1", "--partition", "2/3", "--partition-file", "groups")
            self.assertEqual(cold["shard_executed"], sorted(groups[1]))

    def test_invalid_partition_stops_before_any_unit_runs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "work")
            work = root / "work"
            for name in ("a.test", "b.test"):
                (work / name).write_text("touch ran\n")
            git(work, "add", ".")
            git(work, "commit", "-qm", "two units")
            a, b = ["a.test"], ["b.test"]
            select = ["--partition", "1/2", "--partition-file", "groups"]
            for groups, options in [
                ([a, a], select), ([a, []], select), ([a, b + a], select), ([a, ["x"]], select),
                ([a, b, []], select), ([a, 3], select), (None, select),
                ([a, b], select[:2]), ([a, b], select[2:]), ([a, b], select + ["--mode", "plan"]),
                ([a, b], select + ["--batch", "true"]), ([a, b], ["--partition", "3/2", *select[2:]]),
            ]:
                with self.subTest(groups=groups, options=options):
                    (root / "groups").write_text(json.dumps(groups))
                    result = lit(root, {}, "cached-units", "--store", "store", "--job", "tests",
                                 "--workdir", "work", "--each", "sh {}", "--discover", "*.test",
                                 "--receipt", "receipt", *options)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse((work / "ran").exists() or (root / "receipt").exists())

    def test_check_shards_requires_a_retry_after_batch_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "work")
            work = root / "work"
            (work / "a.test").write_text("exit 0\n")
            git(work, "add", ".")
            git(work, "commit", "-qm", "individual test passes")
            (root / "suite").write_text("a.test\n")
            result = lit(root, {}, "cached-units", "--store", "store", "--job", "tests",
                         "--workdir", "work", "--each", "sh {}", "--batch", "false {}",
                         "--units-file", "suite", "--mode", "enforce", "--shard-run", "one",
                         "--log", "output", "--receipt", "first.json")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            path = root / "first.json"
            row = json.loads(path.read_text())
            batch = row["batch"]
            self.assertEqual((batch["exit_code"], batch["traced"]), (1, 1))
            args = ["check-shards", "--job", "tests", "--mode", "enforce", "--shard-run", "one",
                    "--commit", git(work, "rev-parse", "HEAD"), "--units-file", "suite",
                    "--shards", "1", "first.json"]
            checked = lit(root, {}, *args)
            self.assertEqual(checked.returncode, 0, checked.stderr)
            for change in (dict(exit_code=0), dict(traced=0, traced_after=False), dict(traced=2),
                           dict(traced_after=False), dict(files=0), dict(exit_code=True)):
                with self.subTest(change=change):
                    path.write_text(json.dumps({**row, "batch": {**batch, **change}}))
                    self.assertEqual(lit(root, {}, *args).returncode, 2)

    def test_check_shards_does_not_join_successes_from_two_failed_attempts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "work")
            work = root / "work"
            names = ["a.test", "b.test", "c.test", "d.test"]
            (root / "expected").write_text("\n".join(reversed(names)))
            for name in names:
                (work / name).write_text(f'test "$FAIL_UNIT" != "{name}"\n')
            git(work, "add", ".")
            git(work, "commit", "-qm", "exercise worker verdicts")
            commit = git(work, "rev-parse", "HEAD")

            def run(attempt, worker, fail, code):
                path = f"{attempt}-{worker}.json"
                result = lit(root, {"FAIL_UNIT": fail}, "cached-units", "--store", "store",
                             "--job", "tests", "--workdir", "work", "--each", "sh {}",
                             "--discover", "*.test", "--shard", f"{worker}/2", "--shard-run", attempt,
                             "--mode", "shadow", "--log", "output", "--receipt", path)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                return path

            def check(attempt, *paths, code=2):
                result = lit(root, {}, "check-shards", "--job", "tests", "--shard-run", attempt,
                             "--mode", "shadow", "--commit", commit, "--units-file", "expected",
                             "--shards", "2", *paths)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                return result.stderr if code else json.loads(result.stdout)

            a = [run("first", 1, "a.test", 1), run("first", 2, "a.test", 0)]
            b = [run("retry", 1, "b.test", 0), run("retry", 2, "b.test", 1)]
            check("first", *a)
            check("retry", *b)
            def report(*paths, code):
                result = lit(root, {}, "check-shards", "--report-failures", "--job", "tests",
                             "--shard-run", "first", "--mode", "shadow", "--commit", commit,
                             "--units-file", "expected", "--shards", "2", *paths)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                if code == 2:
                    self.assertEqual(result.stdout, "")
                else:
                    return json.loads(result.stdout)

            failed = report(*reversed(a), code=1)
            self.assertEqual((failed["exit_code"], failed["failed"], failed["unsound"]), (1, ["a.test"], []))
            self.assertEqual((failed["ran"], failed["shard_run"]), (4, "first"))
            # A real test failure cannot hide another worker's missing or foreign result.
            report(a[0], code=2)
            report(a[0], b[1], code=2)
            report(a[0], a[0], code=2)
            row = json.loads((root / a[0]).read_text())
            for bad in (dict(exit_code=0), dict(exit_code=2), dict(failed_reads={}),
                        dict(failed=["a.test"] * 2), dict(unsound=["a.test"]),
                        dict(failed=["b.test"], failed_reads={"b.test": {}}),
                        dict(batch=dict(exit_code=0, files=2, traced=0, traced_after=False))):
                with self.subTest(bad=bad):
                    (root / "bad.json").write_text(json.dumps({**row, **bad}))
                    report("bad.json", a[1], code=2)
            mixed = [b[0], a[1]]
            rows = [json.loads((root / p).read_text()) for p in mixed]
            self.assertEqual([r["exit_code"] for r in rows], [0, 0])
            self.assertEqual(rows[0]["shard_plan"], rows[1]["shard_plan"])
            self.assertEqual(sum(r["ran"] + r["shard_reused"] for r in rows), 4)
            self.assertIn("expected attempt", check("retry", *mixed))

            clean = [run("clean", i, "", 0) for i in (1, 2)]
            # The coordinator only has the receipts and its own expected inputs.
            (root / "store").rename(root / "offline")
            good = check("clean", *reversed(clean), code=0)
            self.assertEqual((good["units"], good["ran"], good["reused"]), (4, 4, 0))
            self.assertEqual(good["shard_plan"], rows[0]["shard_plan"])
            self.assertEqual(check("clean", "--report-failures", *clean, code=0), good)
            check("later", *clean)
            check("clean", clean[0])
            check("clean", clean[0], clean[0])
            # Preserve every count, name and digest but exchange the owners.
            left, right = [json.loads((root / p).read_text()) for p in clean]
            left["shard_executed"], right["shard_executed"] = right["shard_executed"], left["shard_executed"]
            for path, row in zip(clean, (left, right)):
                (root / path).write_text(json.dumps(row))
            self.assertIn("ownership", check("clean", *clean))

    def test_shared_shards_cannot_move_a_failure_to_a_finished_worker(self):
        from concurrent_merge.shards import claim

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "work")
            work = root / "work"
            names = ["a.test", "b.test", "c.test", "d.test"]
            for name in names:
                (work / name).write_text(f"echo ran-{name}\nexit {int(name == 'b.test')}\n")
            git(work, "add", ".")
            git(work, "commit", "-qm", "b always fails")
            commit = git(work, "rev-parse", "HEAD")

            def run(worker, code):
                log = f"worker-{worker}.log"
                result = lit(root, {}, "cached-units", "--store", "store", "--job", "tests",
                             "--workdir", "work", "--each", "sh {}", "--discover", "*.test",
                             "--mode", "enforce", "--audit-rate", "0", "--shard", f"{worker}/2",
                             "--log", log, "--receipt", "receipt.json")
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                if code == 2:
                    self.assertIn("Invalid shard plan", result.stderr)
                    return
                ran = [n for n in names if "ran-" + n in (root / log).read_text()]
                return ran, json.loads((root / "receipt.json").read_text())

            first, row = run(1, 0)
            self.assertEqual(first, ["a.test", "c.test"])
            # Worker two starts only after both successful records are visible.
            second, later = run(2, 1)
            self.assertEqual(later["reusable"], first)
            self.assertEqual(second, ["b.test", "d.test"])
            self.assertEqual(later["failed"], ["b.test"])
            self.assertEqual(row["shard_plan"], later["shard_plan"])
            self.assertEqual(later["reused"], 2)
            self.assertEqual(row["shard_reused"] + later["shard_reused"], 0)
            directory = root / "store/tests"
            self.assertEqual(claim(directory, commit, "enforce", {n: {} for n in names},
                                   second, 1, 2, []), (second, row["shard_plan"], 0))
            plan, = (directory / "shards").glob("*.json")
            broken = json.loads(plan.read_text())
            broken["owners"][1] = 0
            plan.write_text(json.dumps(broken))
            run(2, 2)
            self.assertEqual(json.loads(plan.read_text()), broken)

    def signed_workspace(self, root):
        import subprocess

        repo = root / "work"
        git(root, "init", "-q", "-b", "main", "work")
        git(root, "init", "-q", "--bare", "-b", "main", "remote.git")
        git(repo, "remote", "add", "origin", str(root / "remote.git"))
        (repo / "src").mkdir()
        (repo / ".lit").mkdir()
        with (repo / ".lit/allowed_signers").open("w") as out:
            for who in ("one", "two"):
                key = root / who
                subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key)], check=True)
                out.write(f'{who} namespaces="lit-proof" {key.with_suffix(".pub").read_text()}')

        def command(*args, code=0):
            result = lit(repo, {}, *args)
            self.assertEqual(result.returncode, code, result.stdout + result.stderr)
            return result.stdout

        return repo, command

    @unittest.skipUnless(shutil.which("ssh-keygen"), "signed proof round trip")
    def test_disproved_unit_needs_a_local_trace_before_reuse_or_proof_export(self):
        import gzip
        from concurrent_merge.frontier import from_store

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, command = self.signed_workspace(root)
            a, b = "a.test", "b.test"
            (repo / a).write_text('test "$OUTCOME" = pass\n')
            (repo / b).write_text("exit 0\n")
            (repo / "batch").write_text('for file; do sh "$file" || exit 1; done\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "same input, contradictory audit")
            commit = git(repo, "rev-parse", "HEAD")
            scope = ["--repository", "o/r", "--image", "image"]
            proof = ["--proof-store", "../taken"]

            def units(store, mode, *options, fail=False, rate="0"):
                with patch.dict(os.environ, OUTCOME="fail" if fail else "pass"):
                    command("cached-units", "--store", store, "--job", "tests", "--mode", mode,
                            "--each", "sh {}", "--discover", "*.test", "--audit-rate", rate,
                            "--ignore-env", "OUTCOME", "--receipt", "../receipt.json",
                            "--log", "../test.log", *options, code=int(fail))
                return json.loads((root / "receipt.json").read_text())

            def pack(label):
                command("proof", "pack", "--store", "../local", "--job", "tests", *scope,
                        "--out", "../"+label)
                payload = json.loads(gzip.decompress((root / label).read_bytes()))
                return sorted(payload["jobs"]["tests"]["units"])

            units("../local", "shadow")
            self.assertEqual(pack("before.gz"), [a, b])
            command("proof", "sign", "../before.gz", "--key", "../one")
            command("proof", "push", "../before.gz", "--remote", "origin")
            command("proof", "take", "--remote", "origin", *scope, "--commit", commit,
                    "--signers-at", "HEAD", "--into", "../taken")
            self.assertEqual(units("../other", "plan", *proof)["reusable_by_proof"], 2)
            for store, mode in (("../local", "enforce"), ("../other", "shadow")):
                failed = units(store, mode, *proof, rate="1", fail=True)
                self.assertEqual(failed["unsound"], [a])
                planned = units(store, "plan", *proof)
                self.assertEqual(planned["reusable"], [b])
                self.assertEqual(planned["reusable_by_proof"], 0)
                frontier = from_store(repo / store, "tests", proofs=root / "taken")
                self.assertEqual(sorted(frontier.certs), [b])

            self.assertEqual(pack("after.gz"), [b])
            report = command("slowest-units", "--store", "../local", "--job", "tests")
            self.assertEqual(json.loads(report)["units"], 1)
            batched = units("../local", "enforce", *proof, "--batch", "sh batch {}")
            self.assertEqual(batched["batch"]["files"], 1)
            self.assertEqual(units("../local", "plan", *proof)["reusable"], [b])
            traced = units("../local", "enforce", *proof)
            self.assertEqual((traced["ran"], traced["reused"]), (1, 1))
            self.assertEqual(units("../local", "plan")["reusable"], [a, b])
            self.assertEqual(pack("recovered.gz"), [a, b])
            self.assertEqual(units("../other", "plan", *proof)["reusable"], [b])

    @unittest.skipUnless(shutil.which("ssh-keygen"), "signed proof round trip")
    def test_cached_import_checks_the_current_audit_book(self):
        from concurrent_merge.proof import Book
        from datetime import datetime, timedelta, timezone

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, command = self.signed_workspace(root)
            (repo / "case.test").write_text("true")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "one test")
            commit = git(repo, "rev-parse", "HEAD")
            scope = ["--repository", "o/r", "--image", "image"]
            book = Book()
            path = root / "book.json"
            book.record("one", False, now=datetime.now(timezone.utc) - timedelta(days=1))
            book.save(path)

            def units(store, mode, *args):
                command("cached-units", "--store", store, "--job", "tests", "--mode", mode,
                        "--each", "sh {}", "--discover", "*.test", "--audit-book", "../book.json",
                        "--receipt", "../receipt.json", "--log", "../test.log", *args)
                return json.loads((root / "receipt.json").read_text())

            self.assertEqual(units("../seed", "shadow")["ran"], 1)
            command("proof", "pack", "--store", "../seed", "--job", "tests", *scope, "--out", "../p.gz")
            command("proof", "sign", "../p.gz", "--key", "../one")
            command("proof", "push", "../p.gz", "--remote", "origin")
            take = ["proof", "take", "--remote", "origin", *scope, "--commit", commit,
                    "--signers-at", "HEAD", "--into", "../taken"]
            command(*take, "--audit-book", "../book.json")
            source = ["--proof-store", "../taken"]
            self.assertEqual(units("../local", "plan", *source)["reusable_by_proof"], 1)
            self.assertEqual(units("../audit", "enforce", *source)["audited"], 1)
            book = Book.load(path)
            book.record("one", False)
            book.record_batch("one", ok=20, wrong=0)
            book.save(path)
            self.assertEqual(units("../local", "plan", *source)["reusable"], [])
            self.assertEqual(units("../taken", "plan")["reusable"], [])
            # A different, eligible store can still supply the result.
            more = ["--proof-store", "../seed"]
            self.assertEqual(units("../local", "plan", *source, *more)["reusable_by_proof"], 1)
            result = units("../local", "enforce", *source)
            self.assertEqual((result["ran"], result["reusable_by_proof"]), (1, 0))
            self.assertEqual(result["signer_audits"], {})
            self.assertEqual(Book.load(path).data, book.data)

    @unittest.skipUnless(shutil.which("ssh-keygen"), "signed proof round trip")
    def test_proof_refresh_replaces_eligibility_and_audit_attribution(self):
        import gzip
        from concurrent_merge.frontier import from_store
        from concurrent_merge.proof import unit_path, vouchers

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, command = self.signed_workspace(root)
            (repo / "src/data").write_text("fixture")
            for name in ("shared.test", "single.test"):
                (repo / name).write_text("cat src/data")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "two tests")
            commit = git(repo, "rev-parse", "HEAD")
            scope = ["--repository", "o/r", "--image", "image"]
            store = root / "taken"
            store.mkdir()
            keep = store / "unrelated"
            keep.write_text("keep me")

            def run(dest, mode, glob, *options):
                command("cached-units", "--store", dest, "--job", "tests", "--mode", mode,
                        "--each", "sh {}", "--discover", glob, "--receipt", "../receipt.json",
                        "--log", "../test.log", *options)
                return json.loads((root / "receipt.json").read_text())

            for who, glob, count in (("one", "*.test", 2), ("two", "shared.test", 1)):
                dest = "../store-" + who
                self.assertEqual(run(dest, "shadow", glob)["ran"], count)
                archive = "../" + who + ".json.gz"
                command("proof", "pack", "--store", dest, "--job", "tests", *scope, "--out", archive)
                command("proof", "sign", archive, "--key", "../" + who)
                command("proof", "push", archive, "--remote", "origin")

            for i, (quorum, expected) in enumerate(((1, ["shared.test", "single.test"]),
                                                     (2, ["shared.test"]), (3, []), (2, ["shared.test"]))):
                command("proof", "take", "--remote", "origin", *scope, "--commit", commit,
                        "--signers-at", "HEAD", "--quorum", str(quorum), "--into", "../taken")
                self.assertTrue(unit_path(store / "tests", "single.test").exists())
                # A broken, unlisted record must not interfere with a current import.
                retired = store / "tests/units/retired.json"
                if i == 0:
                    retired.write_text(json.dumps(dict(kind="lit-unit-footprints", commit=commit, units=None)))
                self.assertTrue(retired.exists())
                self.assertEqual(keep.read_text(), "keep me")
                self.assertEqual(vouchers(store, "tests", "single.test"), ["one"] if quorum == 1 else [])
                self.assertEqual(sorted(from_store(root / "empty", "tests", proofs=store).certs), expected)
                report = command("slowest-units", "--store", "../taken", "--job", "tests")
                self.assertEqual(json.loads(report)["units"], len(expected))
                if expected:
                    command("proof", "pack", "--store", "../taken", "--job", "tests", *scope,
                            "--out", "../repacked.gz")
                    repacked = json.loads(gzip.decompress((root / "repacked.gz").read_bytes()))
                    self.assertEqual(sorted(repacked["jobs"]["tests"]["units"]), expected)
                row = run(f"../local-{i}", "enforce", "*.test", "--proof-store", "../taken",
                          "--audit-book", f"../book-{i}.json")
                self.assertEqual(row["reusable"], expected)
                self.assertEqual(row["ran"], 2)
                self.assertEqual(row["reused"], 0)
                self.assertEqual(row["audited"], len(expected))
                audits = {"one": {"ok": len(expected), "wrong": 0}, "two": {"ok": 1, "wrong": 0}}
                self.assertEqual(row["signer_audits"], audits if expected else {})

            # Absent and mismatched signer data cannot turn a managed store
            # back into a plain supplemental cache.
            signers = store / "tests/proof-signers.json"
            signers.unlink()
            for replacement in (None, "broken", '{"single.test":["one"]}'):
                if replacement is not None:
                    signers.write_text(replacement)
                row = run("../plan", "plan", "*.test", "--proof-store", "../taken")
                self.assertEqual(row["reusable"], [])

    @unittest.skipUnless(shutil.which("ssh-keygen"), "signed proof round trip")
    def test_directory_observations_survive_signed_quorum_and_invalidate_on_change(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, command = self.signed_workspace(root)
            (repo / "src/a").write_text("a")
            (repo / "read.test").write_text("cat src/a")
            (repo / "list.test").write_text("ls src")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "observe directories")
            commit = git(repo, "rev-parse", "HEAD")

            def units(store, mode, *options):
                command("cached-units", "--store", store, "--job", "tests", "--mode", mode,
                        "--each", "sh {}", "--discover", "*.test", "--listings", "exact",
                        "--receipt", "../receipt.json", "--log", "../test.log", *options)
                return json.loads((root / "receipt.json").read_text())

            self.assertEqual(units("../source", "shadow")["ran"], 2)
            archive = "../proof.json.gz"
            scope = ["--repository", "o/r", "--image", "image"]
            command("proof", "pack", "--store", "../source", "--job", "tests", *scope, "--out", archive)
            for who in ("one", "two"):
                command("proof", "sign", archive, "--key", "../" + who)
                command("proof", "push", archive, "--remote", "origin")
            command("proof", "take", "--remote", "origin", *scope, "--commit", commit,
                    "--signers-at", "HEAD", "--quorum", "2", "--into", "../taken")
            taken = root / "taken/tests"
            self.assertEqual(json.loads((taken / "proof-signers.json").read_text()),
                             {name: ["one", "two"] for name in ("list.test", "read.test")})
            self.assertEqual(units("../local", "plan", "--proof-store", "../taken")["reusable_by_proof"], 2)
            (repo / "src/b").write_text("b")
            git(repo, "add", "src/b")
            git(repo, "commit", "-qm", "change only the listing")
            plan = units("../local", "plan", "--proof-store", "../taken")
            self.assertEqual(plan["reusable_by_proof"], 1)
            self.assertEqual(plan["reusable"], ["read.test"])

    @unittest.skipUnless(shutil.which("ssh-keygen"), "signed invocation round trip")
    def test_signed_quorum_requires_the_same_invocation_despite_matching_reads(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, command = self.signed_workspace(root)
            (repo / "a.test").write_text("exit 0\n")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "same observations under different commands")
            commit = git(repo, "rev-parse", "HEAD")
            scope = ["--repository", "o/r", "--image", "image"]
            for who in ("one", "two"):
                store = "../store-" + who
                for job, selector in (("same", "one"), ("different", who)):
                    command("cached-units", "--store", store, "--job", job, "--each", "sh {} " + selector,
                            "--discover", "*.test", "--mode", "shadow", "--log", "../test.log")
                archive = "../" + who + ".json.gz"
                command("proof", "pack", "--store", store, "--job", "same", "--job", "different",
                        *scope, "--out", archive)
                command("proof", "sign", archive, "--key", "../" + who)
                command("proof", "push", archive, "--remote", "origin")
            command("proof", "take", "--remote", "origin", *scope, "--commit", commit,
                    "--signers-at", "HEAD", "--quorum", "2", "--into", "../taken")
            for job, expected in (("same", ["a.test"]), ("different", [])):
                command("cached-units", "--store", "../local", "--job", job, "--each", "sh {} one",
                        "--discover", "*.test", "--mode", "plan", "--proof-store", "../taken",
                        "--receipt", "../receipt.json")
                self.assertEqual(json.loads((root / "receipt.json").read_text())["reusable"], expected)

    @unittest.skipUnless(shutil.which("strace"), "needs strace")
    def test_affected_by_separates_a_change_from_what_the_branch_did_since(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "work"
            git(root, "init", "-q", "-b", "main", "work")
            (repo / "src").mkdir()
            source = repo / "src/lib.ts"

            def commit(left, right):
                source.write_text(f"export function left() {{\n  return {left}\n}}\n"
                                  f"export function right() {{\n  return {right}\n}}\n")
                git(repo, "add", ".")
                git(repo, "commit", "-qm", f"{left} {right}")
                return git(repo, "rev-parse", "HEAD")

            # left.test runs only left(), right.test only right().
            for name in ("left.test", "right.test"):
                (repo / name).write_text(name)
            (repo / "worker").write_text(textwrap.dedent("""\
                set -eu
                for arg in "$@"; do
                  case "$arg" in --coverage-dir=*) cover=${arg#*=};; *.test) unit=$arg;; esac
                done
                cat "$unit" src/lib.ts >/dev/null
                case "$unit" in left.test) a=1; b=0;; *) a=0; b=1;; esac
                mkdir -p "$cover"
                printf 'SF:src/lib.ts\\nDA:2,%s\\nDA:5,%s\\nend_of_record\\n' "$a" "$b" > "$cover/lcov.info"
                """))

            def units(mode, glob="*.test", *options):
                result = lit(repo, {}, "cached-units", "--store", "../store", "--job", "tests",
                             "--each", "sh worker {lcov} {}", "--discover", glob, "--symbols", "src/*",
                             "--mode", mode, "--log", "../test.log", "--receipt", "../receipt.json",
                             "--list", "../list", *options)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                return json.loads((root / "receipt.json").read_text())

            def affected(base):
                row = units("plan", "*.test", "--affected-by", base)
                self.assertEqual((row["affected_by"], row["ran"]), (base, 0))
                self.assertEqual((root / "list").read_text().split(), sorted(row["affected"]))
                return sorted(row["affected"])

            first = commit(1, 1)
            self.assertEqual(units("shadow")["ran"], 2)
            self.assertEqual(affected(first), [])
            # The branch changes left() and only right.test is recorded again, so left.test's record is stale.
            base = commit(2, 1)
            units("shadow", "right.test")
            self.assertEqual(affected(base), [])
            commit(2, 2)
            self.assertEqual(sorted(units("plan")["decisions"]), ["left.test", "right.test"])
            self.assertEqual(affected(base), ["right.test"])
            self.assertEqual(affected(first), ["left.test", "right.test"])
            # A change can bring back what the record of a newer main already read, while something else in that
            # record no longer matches: here the worker. Only the commit the change starts from shows it.
            units("shadow", "right.test")
            commit(2, 3)
            (repo / "worker").write_text((repo / "worker").read_text() + "\n")
            git(repo, "commit", "-qam", "another worker")
            base = git(repo, "rev-parse", "HEAD")
            commit(2, 2)
            self.assertEqual(affected(base), ["right.test"])
            units("shadow", "right.test")
            self.assertEqual(affected(base), [])  # its record passed with exactly this change
            (repo / "new.test").write_text("new")
            source.unlink()
            git(repo, "add", "-A")
            git(repo, "commit", "-qm", "a new test and a lost file")
            self.assertEqual(affected(base), ["left.test", "new.test", "right.test"])
            refused = lit(repo, {}, "cached-units", "--store", "../store", "--job", "tests", "--each", "true {}",
                          "--discover", "*.test", "--mode", "enforce", "--affected-by", base)
            self.assertEqual(refused.returncode, 2)
            self.assertIn("Only plan names the units that a change affects", refused.stderr)

    @unittest.skipUnless(shutil.which("ssh-keygen"), "signed coverage round trip")
    def test_quorum_coverage_respects_both_executions_after_a_function_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, command = self.signed_workspace(root)
            source = repo / "src/lib.ts"
            initial = ("export function left() {\n  return 1\n}\n"
                       "export function right() {\n  return 2\n}\n"
                       "export function unused() {\n  return 3\n}\n")
            source.write_text(initial)
            for name in ("a.test", "b.test", "same.test", "twice.test"):
                (repo / name).write_text(name)
            # Each execution reads the same files. Swap which test runs
            # right() so either choice of first signer would miss a change.
            (repo / "worker").write_text(textwrap.dedent("""\
                set -eu
                for arg in "$@"; do
                  case "$arg" in --coverage-dir=*) cover=${arg#*=};; *.test) unit=$arg;; esac
                done
                cat "$unit" >/dev/null
                # grep below opens the source once. Only one signer also
                # reads the raw file, and only for twice.test.
                if [ "$GITHUB_JOB-$unit" = two-twice.test ]; then cat src/lib.ts >/dev/null; fi
                case "$GITHUB_JOB-$unit" in one-b.test|two-a.test) a=0; b=1;; *) a=1; b=0;; esac
                if [ -n "${cover:-}" ]; then
                  mkdir -p "$cover"
                  printf 'SF:src/lib.ts\\nDA:2,%s\\nDA:5,%s\\nDA:8,0\\nend_of_record\\n' "$a" "$b" > "$cover/lcov.info"
                fi
                if [ "$a" = 1 ]; then grep -q 'return 1' src/lib.ts; else grep -q 'return 2' src/lib.ts; fi
                """))
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "observe different functions")
            commit = git(repo, "rev-parse", "HEAD")

            def units(store, who, mode, *options, code=0):
                # Keep one invocation across signers. Simulate the two execution
                # paths using the run metadata that already differs between jobs.
                with patch.dict(os.environ, GITHUB_JOB=who):
                    command("cached-units", "--store", store, "--job", "tests", "--mode", mode,
                            "--each", "sh worker {lcov} {}", "--discover", "*.test",
                            "--symbols", "src/*.ts", "--receipt", "../receipt.json", "--log", "../test.log",
                            *options, code=code)
                return json.loads((root / "receipt.json").read_text())

            scope = ["--repository", "o/r", "--image", "image"]
            for who in ("one", "two"):
                store = "../store-" + who
                self.assertEqual(units(store, who, "shadow")["ran"], 4)
                archive = "../" + who + ".json.gz"
                command("proof", "pack", "--store", store, "--job", "tests", *scope, "--out", archive)
                command("proof", "sign", archive, "--key", "../" + who)
                command("proof", "push", archive, "--remote", "origin")
            command("proof", "take", "--remote", "origin", *scope, "--commit", commit,
                    "--signers-at", "HEAD", "--quorum", "2", "--into", "../taken")
            proof = ["--proof-store", "../taken", "--audit-book", "../book.json"]
            # The quorum never called unused(), but every signer observed
            # its presence in the export namespace.
            source.write_text(initial.replace("export function unused", "function unused"))
            git(repo, "commit", "-qam", "hide an uncalled export")
            self.assertEqual(units("../local", "one", "plan", *proof)["reusable"], [])
            for edit, expected in ((3, ["a.test", "b.test", "same.test"]), (1, []), (2, ["same.test"])):
                source.write_text(initial.replace(f"return {edit}", f"return -{edit}"))
                git(repo, "commit", "-qam", f"change function {edit}")
                plan = units("../local", "one", "plan", *proof)
                self.assertEqual(plan["reusable"], expected)
                self.assertNotIn("twice.test", plan["reusable"])
                self.assertEqual(plan["reusable_by_proof"], len(expected))
            result = units("../local", "one", "enforce", *proof, code=1)
            self.assertEqual(result["failed"], ["b.test"])
            self.assertEqual(result["unsound"], [])
            self.assertEqual(result["ran"], 4)
            self.assertEqual(result["signer_audits"], {who: {"ok": 1, "wrong": 0} for who in ("one", "two")})

    def test_a_late_audit_cannot_restore_trust_after_a_concurrent_failure(self):
        from concurrent.futures import ThreadPoolExecutor
        import time

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            (repo / "case.test").write_text("fixture")
            (repo / "worker").write_text(
                'if test "$ACTION" = hold; then\n'
                '  touch ../started\n'
                '  i=0; while ! test -e ../resume; do\n'
                '    i=$((i+1)); test "$i" -lt 600 || exit 3; sleep .05\n'
                '  done\n'
                'fi\n'
                'test "$ACTION" != fail\n'
            )
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "one audited file")
            path = root / "book.json"

            def run(store, action):
                opts = (["--mode", "shadow"] if store == "proof" else
                        ["--mode", "enforce", "--proof-store", "proof", "--audit-book", path.name])
                proc = lit(root, {"ACTION": action}, "cached-units", "--workdir", "repo", "--store", store,
                           "--job", "tests", "--each", "sh worker {}", "--discover", "*.test",
                           "--ignore-env", "ACTION", "--receipt", store + ".json", *opts)
                self.assertEqual(proc.returncode, int(action == "fail"), proc.stdout + proc.stderr)
                return json.loads((root / (store + ".json")).read_text())

            self.assertEqual(run("proof", "pass")["ran"], 1)
            (root / "proof/tests/proof-signers.json").write_text(json.dumps({"case.test": ["bench"]}))
            with ThreadPoolExecutor(max_workers=1) as pool:
                late = pool.submit(run, "slow", "hold")
                try:
                    until = time.monotonic() + 15
                    while not (root / "started").exists() and not late.done() and time.monotonic() < until:
                        time.sleep(.02)
                    self.assertTrue((root / "started").exists())
                    self.assertEqual(run("fast", "fail")["unsound"], ["case.test"])
                    reset = json.loads(path.read_text())["signers"]["bench"]
                    self.assertEqual((reset["clean"], reset["failed"]), (0, 1))
                    self.assertTrue(reset["reset"])
                finally:
                    (root / "resume").touch()
                # The receipt describes the work. It earns no credit across a reset.
                self.assertEqual(late.result()["signer_audits"], {"bench": {"ok": 1, "wrong": 0}})
            self.assertEqual(json.loads(path.read_text())["signers"]["bench"], reset)

    def test_failed_audits_are_visible_before_the_next_trace_finishes(self):
        from concurrent.futures import ThreadPoolExecutor
        import time

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            index = {"a.test": ["good", "shared"], "b.test": ["shared", "other"],
                     "c.test": ["shared"], "d.test": ["good"]}
            for name in index:
                (repo / name).write_text("fixture")
            (repo / "worker").write_text(
                'test "$AUDIT" = yes || exit 0\n'
                'case "$1" in\n'
                '  b.test|c.test) exit 1;;\n'
                '  d.test) touch ../waiting\n'
                '    i=0; while ! test -e ../resume; do\n'
                '      i=$((i+1)); test "$i" -lt 600 || exit 3; sleep .05\n'
                '    done;;\n'
                'esac\n'
            )
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "interrupted audit")
            book = root / "book.json"

            def run(store, mode):
                extra = [] if store == "proof" else ["--proof-store", "proof", "--audit-book", book.name]
                proc = lit(root, {"AUDIT": "yes" if mode == "enforce" else "no"},
                           "cached-units", "--workdir", "repo", "--store", store, "--job", "tests",
                           "--each", "sh worker {}", "--discover", "*.test", "--mode", mode,
                           "--ignore-env", "AUDIT", "--receipt", mode + ".json", *extra)
                self.assertEqual(proc.returncode, int(mode == "enforce"), proc.stdout + proc.stderr)
                return json.loads((root / (mode + ".json")).read_text())

            self.assertEqual(run("proof", "shadow")["ran"], 4)
            (root / "proof/tests/proof-signers.json").write_text(json.dumps(index))
            with ThreadPoolExecutor(max_workers=1) as pool:
                work = pool.submit(run, "local", "enforce")
                try:
                    until = time.monotonic() + 15
                    while not (root / "waiting").exists() and not work.done() and time.monotonic() < until:
                        time.sleep(.02)
                    self.assertTrue((root / "waiting").exists())
                    self.assertFalse((root / "enforce.json").exists())
                    during = json.loads(book.read_text())["signers"]
                    self.assertEqual({s: row["failed"] for s, row in during.items()}, {"shared": 2, "other": 1})
                    self.assertEqual(run("local", "plan")["reusable"], ["d.test"])
                    self.assertEqual(run("peer", "plan")["reusable"], ["d.test"])
                finally:
                    (root / "resume").touch()
                result = work.result()
            self.assertEqual(result["unsound"], ["b.test", "c.test"])
            self.assertEqual(result["signer_audits"], {
                "shared": {"ok": 1, "wrong": 2}, "good": {"ok": 2, "wrong": 0}, "other": {"ok": 0, "wrong": 1}})
            after = json.loads(book.read_text())["signers"]
            self.assertEqual(after.pop("good"), dict(clean=2, failed=0, reset=None))
            self.assertEqual(after, during)

    def test_one_missed_audit_resets_the_signer_regardless_of_filename_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            names = [f"{i:02}.test" for i in range(21)]
            for name in names:
                (repo / name).write_text("fixture")
            (repo / "worker").write_text('cat "$1" >/dev/null\ntest "$1" != "$FAIL_ONE"\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "independent test units")

            def run(store, mode, *opts, fail=""):
                proc = lit(root, {"FAIL_ONE": fail}, "cached-units", "--workdir", "repo",
                           "--store", store, "--job", "tests", "--each", "sh worker {}",
                           "--discover", "*.test", "--mode", mode, "--ignore-env", "FAIL_ONE",
                           "--receipt", "result.json", *opts)
                self.assertEqual(proc.returncode, 1 if fail else 0, proc.stdout + proc.stderr)
                return json.loads((root / "result.json").read_text())

            self.assertEqual(run("proof", "shadow")["ran"], 21)
            index = {name: ["shared"] for name in names}
            index[names[1]].append("independent")
            (root / "proof/tests/proof-signers.json").write_text(json.dumps(index))
            path = root / "book.json"
            for i in (0, 10, 20):
                with self.subTest(failed_position=i):
                    path.write_text(json.dumps(dict(kind="lit-audit-book", version=1, parent=None,
                                                    signers={"shared": dict(clean=19, failed=2, reset=None)})))
                    result = run(f"audit-{i}", "enforce", "--proof-store", "proof",
                                 "--audit-book", "book.json", fail=names[i])
                    self.assertEqual(result["unsound"], [names[i]])
                    self.assertEqual(result["signer_audits"], {
                        "shared": {"ok": 20, "wrong": 1}, "independent": {"ok": 1, "wrong": 0}})
                    signers = json.loads(path.read_text())["signers"]
                    self.assertEqual(signers["shared"]["clean"], 0)
                    self.assertEqual(signers["shared"]["failed"], 3)
                    self.assertIsNotNone(signers["shared"]["reset"])
                    self.assertEqual(signers["independent"], dict(clean=1, failed=0, reset=None))

    def test_function_coverage_cannot_clear_a_change_to_the_executable_bit(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            git(repo, "config", "core.filemode", "true")
            source = repo / "lib.ts"
            source.write_text("export function used() {\n  return 1\n}\nexport function cold() {\n  return 2\n}\n")
            source.chmod(0o644)
            (repo / "other").write_text("first")
            (repo / "a.test").write_text(textwrap.dedent("""\
                set -eu
                for arg in "$@"; do
                  case "$arg" in --coverage-dir=*) cover=${arg#*=};; esac
                done
                mkdir -p "$cover"
                printf 'SF:lib.ts\\nDA:2,1\\nDA:5,0\\nend_of_record\\n' > "$cover/lcov.info"
                cat lib.ts other > /dev/null
                test ! -x lib.ts
                """))
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "ordinary source")
            base = git(repo, "rev-parse", "HEAD")

            def run(mode, *extra, code=0):
                proc = lit(root, {}, "cached-units", "--workdir", "repo", "--job", "tests",
                           "--each", "sh {} {lcov}", "--store", "store", "--discover", "*.test",
                           "--symbols", "*.ts", "--mode", mode, "--audit-rate", "0",
                           "--log", "run.log", "--receipt", "receipt.json", *extra)
                self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
                return json.loads((root / "receipt.json").read_text())

            self.assertEqual(run("shadow")["ran"], 1)
            source.chmod(0o755)
            git(repo, "commit", "-qam", "same contents, different mode")
            self.assertEqual(git(repo, "rev-parse", "HEAD:lib.ts"), git(repo, "rev-parse", base + ":lib.ts"))
            plan = run("plan", "--affected-by", base)
            self.assertEqual(plan["reusable"], [])
            self.assertEqual(plan["affected"]["a.test"], [{"kind": "changed", "path": "lib.ts"}])
            self.assertEqual(run("enforce", code=1)["ran"], 1)

            # Now only the comparison base has a different mode. Another input
            # changed before that base, so the stored pass no longer suffices.
            (repo / "other").write_text("second")
            git(repo, "commit", "-qam", "unrelated earlier change")
            before = git(repo, "rev-parse", "HEAD")
            source.chmod(0o644)
            git(repo, "commit", "-qam", "restore mode")
            self.assertEqual(run("plan", "--affected-by", before)["affected"]["a.test"],
                             [{"kind": "changed", "path": "lib.ts"}])

    def test_unit_cache_return_before_the_first_interior_line(self):
        # Use the lines reported by Bun for check(true). Exercise the CLI
        # even on workers that don't have a JavaScript runtime installed.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            source = repo / "lib.ts"
            original = ("export function check(ok: boolean) { if (ok) return 1\n  return 0\n}\n"
                        "export function cold() {\n  return 2\n}\n")
            source.write_text(original)
            (repo / "a.test").write_text(textwrap.dedent("""\
                set -eu
                for arg in "$@"; do
                  case "$arg" in --coverage-dir=*) cover=${arg#*=};; esac
                done
                mkdir -p "$cover"
                printf 'SF:lib.ts\\nDA:1,1\\nDA:2,0\\nDA:4,0\\nDA:5,0\\nend_of_record\\n' > "$cover/lcov.info"
                grep -q 'if (ok) return 1' lib.ts
                """))
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "hit on declaration")
            (root / "units").write_text("a.test\n")

            def run(mode, code=0):
                proc = lit(root, {}, "cached-units", "--workdir", "repo", "--job", "tests",
                           "--each", "sh {} {lcov}", "--store", "store", "--units-file", "units",
                           "--symbols", "*.ts", "--mode", mode, "--audit-rate", "0",
                           "--log", "run.log", "--receipt", "receipt.json")
                self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
                return json.loads((root / "receipt.json").read_text())

            self.assertEqual(run("shadow")["ran"], 1)
            source.write_text(original.replace("return 2", "return 3"))
            git(repo, "commit", "-qam", "cold function")
            self.assertEqual(run("plan")["reusable"], ["a.test"])
            source.write_text(original.replace("return 1", "return 7"))
            git(repo, "commit", "-qam", "change opening line")
            self.assertEqual(run("plan")["reusable"], [])
            self.assertEqual(run("enforce", code=1)["failed"], ["a.test"])

    def test_unit_cache_function_coverage_shards_batch_and_signed_audits(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            (repo / "src").mkdir()
            source = repo / "src/lib.ts"
            source.write_text("export function used() {\n  return 1\n}\n"
                              "export function other() {\n  return 2\n}\n")
            for name in ("used", "other"):
                (repo / (name + ".test")).write_text(name)
            (repo / "worker").write_text(textwrap.dedent("""\
                set -eu
                for p in "$@"; do
                  case "$p" in --coverage-dir=*) cover=${p#*=};; *.test) unit=$p;; esac
                done
                cat "$unit" src/lib.ts > /dev/null
                mkdir -p scratch
                echo output > scratch/generated
                if [ "$unit" = used.test ]; then a=1; b=0; else a=0; b=1; fi
                if [ -n "${cover:-}" ]; then
                  mkdir -p "$cover"
                  printf 'SF:src/lib.ts\\nDA:2,%s\\nDA:5,%s\\nend_of_record\\n' "$a" "$b" > "$cover/lcov.info"
                fi
                if [ "$unit" = other.test ] && grep -q 'return -1' src/lib.ts; then exit 1; fi
                test -z "${ZZ_LIT_FAIL_AUDIT:-}"
                """))
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "two independent functions")
            (root / "pinned.txt").write_text("used.test\n")
            def run(store, mode, *options, fail=False, code=0):
                argv = ["cached-units", "--workdir", "repo", "--store", store, "--job", "tests",
                        "--each", "sh worker {lcov} {}", "--symbols", "src/*.ts", "--scratch", "scratch/",
                        "--discover", "*.test", "--mode", mode, "--ignore-env", "*", "--audit-rate", "0",
                        "--list", "list.txt", "--log", "test.log", "--receipt", "receipt.json", *options]
                env = {"LC_ALL": "C", "ZZ_LIT_FAIL_AUDIT": "1" if fail else ""}
                if os.environ.get("LIT_BIN"):
                    pair = lit(root, env, "parity", *argv)
                    self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
                    self.assertIn(f"(exit {code})", pair.stdout)
                proc = lit(root, dict(env, LIT_PYTHON=str(root / "unavailable")), *argv)
                self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
                result = json.loads((root / "receipt.json").read_text())
                self.assertEqual((root / "list.txt").read_text().splitlines(), sorted(result["decisions"]))
                return result
            self.assertEqual(run("proof", "shadow")["ran"], 2)
            self.assertEqual(run("proof", "enforce")["reused"], 2)
            self.assertEqual(run("fresh", "enforce", "--batch", "true {}")["batch"]["files"], 2)
            self.assertFalse((root / "fresh/tests/units").exists())
            for shard in ("1/2", "2/2"):
                row = run("shards", "shadow", "--shard", shard, "--pin-file", "pinned.txt")
                self.assertEqual(row["ran"], 1)
            (root / "proof/tests/proof-signers.json").write_text(json.dumps(
                {"used.test": ["alice", "bob"], "other.test": ["bob"]}))
            proved = run("other", "enforce", "--proof-store", "proof", "--audit-book", "book.json")
            self.assertEqual(proved["reusable_by_proof"], 2)
            self.assertEqual(proved["signer_audits"], {"alice": {"ok": 1, "wrong": 0},
                                                      "bob": {"ok": 2, "wrong": 0}})
            wrong = run("audit", "enforce", "--proof-store", "proof", "--audit-book", "book.json", fail=True, code=1)
            self.assertEqual(wrong["unsound"], ["other.test", "used.test"])
            self.assertEqual(json.loads((root / "book.json").read_text())["signers"]["bob"]["failed"], 2)
            source.write_text(source.read_text().replace("return 2", "return -1"))
            git(repo, "commit", "-qam", "change only other")
            planned = run("proof", "plan")
            self.assertEqual(planned["reusable_by_function"], 1)
            self.assertEqual(planned["reusable"], ["used.test"])
            result = run("proof", "enforce", "--batch", "false {}", code=1)
            self.assertTrue(result["batch"]["traced_after"])
            self.assertEqual(result["failed"], ["other.test"])
            self.assertIn("src/lib.ts", result["failed_reads"]["other.test"]["tracked"])

    def test_retry_receipt_keeps_failures_beyond_the_ledger_sample(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "repo")
            repo = root / "repo"
            failed = [f"{i:03}.test" for i in range(201)]
            for name in failed:
                (repo / name).write_text("exit 1\n")
            (repo / "pass.test").write_text("exit 0\n")
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "one more failure than the history sample")
            result = lit(root, {}, "cached-units", "--workdir", "repo", "--store", "store",
                         "--job", "suite", "--each", "sh {}", "--discover", "*.test",
                         "--mode", "enforce", "--log", "run.log", "--receipt", "receipt.json")
            self.assertEqual(result.returncode, 1, result.stderr)
            receipt = json.loads((root / "receipt.json").read_text())
            self.assertEqual(receipt["failed"], failed)
            self.assertEqual(sorted(receipt["failed_reads"]), failed)
            self.assertEqual(json.loads(result.stdout)["failed"], len(failed))
            history = json.loads((root / "store/suite/ledger.jsonl").read_text())
            self.assertEqual(history["failed"], failed[:200])

    def test_github_bun_completion_precedes_a_passing_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "repo")
            repo = root / "repo"
            for name in ("a.test.ts", "b.test.ts"):
                (repo / name).write_text("exit 0\n")
            (repo / "batch").write_text('cat ../report\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "two files")
            (root / "units").write_text("b.test.ts\na.test.ts\n")
            first = "::group::a.test.ts:\n(pass) a\n::endgroup::\n"
            second = "::group::./b.test.ts:\n(pass) b\n::endgroup::\n"
            summary = " 2 pass\n 0 fail\nRan 2 tests across 2 files. [1.00ms]\n"
            full = first + second + summary
            for i, output in enumerate((full, full.replace("\n", "\r\n"), "", first, first * 2 + summary,
                                        full.replace("2 pass", "1 pass"), full.replace("0 fail", "1 fail"),
                                        full.replace("b.test", "x.test"), full + "aborted\n",
                                        second + first + summary, full + summary)):
                with self.subTest(i=i):
                    (root / "report").write_bytes(output.encode())
                    receipt = root / f"result-{i}.json"
                    result = lit(root, {}, "cached-units", "--workdir", "repo", "--store", "store",
                                 "--job", "suite", "--each", "sh {}", "--batch", "sh batch {}",
                                 "--batch-report", "bun-github", "--units-file", "units",
                                 "--mode", "enforce", "--shard-run", f"try-{i}", "--receipt", str(receipt))
                    if i < 2:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertEqual(json.loads(receipt.read_text())["ran"], 2)
                    else:
                        self.assertEqual(result.returncode, 2, result.stderr)
                        self.assertIn("Bun", result.stderr)
                        self.assertFalse(receipt.exists())

    def test_bun_batch_does_not_lose_the_second_file_after_a_passing_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-q", "-b", "main", "repo")
            repo = root / "repo"
            (repo / "a.test.ts").write_text("exit 0\n")
            (repo / "ok.test.ts").write_text("exit 0\n")
            for name in ("b.test.ts", "two words.test.ts"):
                (repo / name).write_text("exit 1\n")
            (repo / "batch").write_text(textwrap.dedent("""\
                cat ../report
                exit "$BATCH_STATUS"
                """))
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "individual retry of a passes but b fails")
            failure = "::group::a.test.ts:\n(fail) first\n::endgroup::\n"
            short = "Ran 1 test across 1 file. [1.00ms]\n"
            full = "Ran 2 tests across 2 files. [2.00ms]\n"
            for label, second, report in (
                ("early", "b.test.ts", failure + short),
                ("multiple", "b.test.ts", failure + full + full),
                ("suffix", "b.test.ts", failure + full + "aborted\n"),
                ("space", "two words.test.ts", failure + "::group::two words.test.ts:\n"
                 "(fail) second\n::endgroup::\n" + full),
                ("missing", "b.test.ts", short),
                ("pass", "ok.test.ts", full),
            ):
                with self.subTest(label=label):
                    (root / "units").write_text(f"a.test.ts\n{second}\n")
                    (root / "report").write_text(report)
                    receipt = root / f"{label}.json"
                    status = "0" if label in ("missing", "pass") else "1"
                    result = lit(root, {"BATCH_STATUS": status}, "cached-units", "--workdir", "repo",
                                 "--store", label, "--job", "tests", "--each", "sh {}", "--batch",
                                 "sh batch {}", "--batch-report", "bun", "--units-file", "units",
                                 "--mode", "enforce", "--log", "out", "--shard-run", label,
                                 "--receipt", str(receipt))
                    if label == "missing":
                        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                        self.assertIn("Bun batch summary", result.stderr)
                        self.assertFalse(receipt.exists())
                    else:
                        passed = label == "pass"
                        self.assertEqual(result.returncode, 0 if passed else 1, result.stdout + result.stderr)
                        row = json.loads(receipt.read_text())
                        self.assertEqual(row["batch"]["traced"], 0 if passed else 2)
                        self.assertEqual(row["failed"], [] if passed else [second])

    def test_a_failed_bun_batch_traces_only_the_files_bun_names(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            for name in ("a", "b", "c"):
                (repo / f"{name}.test.ts").write_text(name)
            (repo / "worker").write_text("cat \"$1\" > /dev/null\n")
            (repo / "batch").write_text(textwrap.dedent("""\
                for f in "$@"; do cat "$f" > /dev/null; done
                printf '::group::./a.test.ts:\\n(pass) fine [1ms]\\n::endgroup::\\n(fail) outside a group [1ms]\\n::group::./b.test.ts:\\n(fail) flaky [1ms]\\n::endgroup::\\n\\n Ran 3 tests across 3 files. [2ms]\\n' | sed 's/^ //'
                exit 1
                """))
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "three tests")
            def run(store, *options):
                argv = ["cached-units", "--workdir", "repo", "--store", store, "--job", "tests",
                        "--each", "sh worker {}", "--batch", "sh batch {}", "--discover", "*.test.ts",
                        "--mode", "enforce", "--ignore-env", "*", "--audit-rate", "0",
                        "--log", "test.log", "--receipt", "receipt.json", *options]
                env = {"LC_ALL": "C"}
                if os.environ.get("LIT_BIN"):
                    pair = lit(root, env, "parity", *argv)
                    self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
                proc = lit(root, dict(env, LIT_PYTHON=str(root / "unavailable")), *argv)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                return json.loads((root / "receipt.json").read_text())
            named = run("named", "--batch-report", "bun")
            self.assertEqual(named["batch"]["traced"], 1)
            self.assertEqual(named["ran"], 3)
            self.assertEqual(named["failed"], [])
            every = run("every")
            self.assertEqual(every["batch"]["traced"], 3)
            bad = lit(root, {}, "cached-units", "--store", "s", "--job", "j", "--each", "x {}", "--discover", "*.ts",
                      "--batch-report", "jest")
            self.assertEqual(bad.returncode, 2)
            self.assertIn("invalid choice: 'jest'", bad.stderr)

    def test_a_passing_file_that_saves_no_record_says_why(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            (repo / "kept.test").write_text("kept")
            (repo / "leaky.test").write_text("leaky")
            (repo / "worker").write_text('cat "$1" > /dev/null\n[ "$1" = kept.test ] || { cat built.txt > /dev/null; echo again >> built.txt; }\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "two tests")
            (repo / "built.txt").write_text("left by an earlier step")
            argv = ["cached-units", "--workdir", "repo", "--store", "store", "--job", "tests",
                    "--each", "sh worker {}", "--discover", "*.test", "--mode", "enforce",
                    "--ignore-env", "*", "--audit-rate", "0", "--receipt", "receipt.json"]
            env = {"LC_ALL": "C"}
            if os.environ.get("LIT_BIN"):
                pair = lit(root, env, "parity", *argv)
                self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
            proc = lit(root, dict(env, LIT_PYTHON=str(root / "unavailable")), *argv)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            receipt = json.loads((root / "receipt.json").read_text())
            self.assertEqual(receipt["failed"], [])
            self.assertEqual(sorted(receipt["unrecorded"]), ["leaky.test"])
            self.assertEqual(receipt["unrecorded"]["leaky.test"]["incomplete"],
                             ["modified untracked files after reading them"])
            self.assertEqual(receipt["unrecorded"]["leaky.test"]["rewritten"], ["built.txt"])

    def test_a_file_the_run_makes_with_o_creat_is_not_an_unknown_input(self):
        # bun opens every file it writes with O_WRONLY|O_CREAT and no O_TRUNC, so its first touch looks like a
        # read. A build that wrote dist/ and then read it back saved no record at all.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            (repo / "built.test").write_text("built")
            (repo / "worker").write_text(
                'import os, sys\n'
                'os.makedirs("dist", exist_ok=True)\n'
                'fd = os.open("dist/out.txt", os.O_WRONLY | os.O_CREAT, 0o644)\n'
                'os.write(fd, open(sys.argv[1]).read().encode()); os.close(fd)\n'
                'assert open("dist/out.txt").read() == "built"\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "a build")
            argv = ["cached-units", "--workdir", "repo", "--store", "store", "--job", "tests",
                    "--each", "python3 worker {}", "--discover", "*.test", "--mode", "enforce",
                    "--ignore-env", "*", "--audit-rate", "0", "--receipt", "receipt.json"]
            env = {"LC_ALL": "C"}
            if os.environ.get("LIT_BIN"):
                pair = lit(root, env, "parity", *argv)
                self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
                (repo / "dist" / "out.txt").unlink(missing_ok=True)
            proc = lit(root, dict(env, LIT_PYTHON=str(root / "unavailable")), *argv)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            receipt = json.loads((root / "receipt.json").read_text())
            self.assertEqual(receipt["failed"], [])
            self.assertNotIn("built.test", receipt.get("unrecorded", {}))
            (repo / "dist" / "out.txt").unlink()
            proc = lit(root, dict(env, LIT_PYTHON=str(root / "unavailable")), *argv)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            receipt = json.loads((root / "receipt.json").read_text())
            self.assertEqual(receipt["reused"], 1, receipt)

    def test_job_cache_shadow_enforce_audit_and_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            outer = Path(tmp)
            root = outer / "fixtures"
            repo = root / "repo"
            repo.mkdir(parents=True)
            git(repo, "init", "-q", "-b", "main")
            (repo / "input").write_text("ok")
            (repo / "ci.sh").write_text(
                'cat input; printf executed > ran; test -z "$ZZ_LIT_BREAK" || exit 9\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "cacheable job")
            marker = repo / "ran"
            store = outer / "persistent store"
            def run(mode, rate="0", broken=False, code=0):
                argv = ["cached-run", "--workdir", str(repo), "--store", str(store), "--job", "suite",
                        "--audit-rate", rate, "--mode", mode, "--ignore-env", "*", "--log", "ci.log",
                        "--receipt", "receipt.json", "--test", "sh", "ci.sh"]
                env = {"ZZ_LIT_BREAK": "1" if broken else "", "LC_ALL": "C"}
                if os.environ.get("LIT_BIN"):
                    ledger = store / "suite/ledger.jsonl"
                    before = ledger.read_bytes() if ledger.exists() else None
                    pair = lit(root, env, "parity", *argv)
                    self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
                    self.assertIn(f"(exit {code})", pair.stdout)
                    self.assertEqual(ledger.read_bytes() if ledger.exists() else None, before)
                env["LIT_PYTHON"] = str(outer / "unavailable")
                proc = lit(root, env, *argv)
                self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
                return proc, json.loads((root / "receipt.json").read_text())
            _, first = run("shadow")
            self.assertEqual((first["decision"], first["compared"]), ("ran", 0))
            _, shadow = run("shadow")
            self.assertTrue(shadow["predicted_reuse"] and shadow["sound"])
            marker.unlink()
            _, reused = run("enforce")
            self.assertEqual(reused["decision"], "reused")
            self.assertFalse(marker.exists())
            _, audit = run("enforce", rate="1", broken=True, code=9)
            self.assertEqual(audit["decision"], "audited")
            self.assertFalse(audit["sound"])
            self.assertTrue(marker.exists())
            (repo / "input").write_text("modified")
            proc, _ = run("enforce", broken=True, code=9)
            self.assertIn("running the job without a footprint", proc.stderr)
            ledger = [json.loads(s) for s in (store / "suite/ledger.jsonl").read_text().splitlines()]
            self.assertEqual([v["decision"] for v in ledger], ["ran", "ran", "reused", "audited"])

    def test_job_cache_retires_all_passes_for_the_disproved_command(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            git(root, "init", "-q", "-b", "main", "repo")
            (repo / "ci.sh").write_text('printf executed > ran\nexit "$LIT_FIXTURE_STATUS"\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "test an intentionally omitted input")

            def run(mode="enforce", code=0, rate=0, args=("a b",)):
                (repo / "ran").unlink(missing_ok=True)
                result = lit(root, {"LIT_FIXTURE_STATUS": str(code)}, "cached-run", "--workdir", "repo",
                             "--store", "store", "--job", "suite", "--mode", mode, "--audit-rate", str(rate),
                             "--ignore-env", "LIT_FIXTURE_STATUS", "--receipt", "receipt.json", "--log",
                             "test.log", "--test", "sh", "ci.sh", *args)
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                row = json.loads((root / "receipt.json").read_text())
                self.assertEqual(row["exit_code"], code)
                self.assertEqual((repo / "ran").exists(), row["decision"] != "reused")
                return row

            self.assertEqual(run(args=("a", "b"))["decision"], "ran")
            for mode in ("enforce", "shadow"):
                with self.subTest(mode=mode):
                    self.assertEqual(run("shadow")["decision"], "ran")
                    self.assertTrue(run("shadow")["predicted_reuse"])
                    self.assertEqual(run()["decision"], "reused")
                    contradiction = run(mode, code=9, rate=1)
                    self.assertFalse(contradiction["sound"])
                    self.assertTrue(contradiction["predicted_reuse"])
                    self.assertEqual(run(args=("a", "b"))["decision"], "reused")
                    after = run(code=9)
                    self.assertEqual((after["decision"], after["prior"]), ("ran", None))
                    self.assertEqual(run()["decision"], "ran")
                    self.assertEqual(run()["decision"], "reused")
            counters = list((root / "store/suite/invalidations").iterdir())
            self.assertEqual(len(counters), 1)
            self.assertEqual(counters[0].stat().st_size, 2)
            counters[0].write_bytes(b"")
            result = lit(root, {"LIT_FIXTURE_STATUS": "9"}, "cached-run", "--workdir", "repo",
                         "--store", "store", "--job", "suite", "--mode", "enforce", "--ignore-env",
                         "LIT_FIXTURE_STATUS", "--test", "sh", "ci.sh", "a b")
            self.assertEqual(result.returncode, 9)
            self.assertIn("running the job without a footprint", result.stderr)

    def test_failed_audit_is_not_retried_when_the_ledger_cannot_be_written(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            git(root, "init", "-q", "-b", "main", "repo")
            (repo / "ci.sh").write_text(
                'if test "$FAULT" = yes; then test -f attempted && exit 0; touch attempted; exit 7; fi\n')
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "second invocation would hide the first failure")
            args = ["cached-run", "--workdir", "repo", "--store", "store", "--job", "suite",
                    "--mode", "enforce", "--audit-rate", "1", "--ignore-env", "FAULT",
                    "--receipt", "receipt.json", "--test", "sh", "ci.sh"]
            self.assertEqual(lit(root, {"FAULT": "no"}, *args).returncode, 0)
            ledger = root / "store/suite/ledger.jsonl"
            ledger.rename(ledger.with_suffix(".saved"))
            ledger.mkdir()
            result = lit(root, {"FAULT": "yes"}, *args)
            self.assertEqual(result.returncode, 7, result.stdout + result.stderr)
            self.assertIn("Retire this cache store", result.stderr)
            self.assertFalse(json.loads((root / "receipt.json").read_text())["sound"])

    def test_real_processes_create_compatible_job_and_unit_records(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            git(repo, "init", "-q", "-b", "main")
            (repo / "src").mkdir()
            (repo / "src/input").write_text("hello\n")
            (repo / "worker").write_text(textwrap.dedent("""\
                set -eu
                cat src/input
                ls src >/dev/null
                test ! -e src/missing
                printf produced > created
                test "$1" != case-b
                """))
            git(repo, "add", ".")
            git(repo, "commit", "-qm", "record inputs")
            def run(*args):
                if os.environ.get("LIT_BIN"):
                    pair = lit(root, {"LC_ALL": "C"}, "parity", *args)
                    self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
                    self.assertIn("(exit 0)", pair.stdout)
                proc = lit(root, {"LC_ALL": "C", "LIT_PYTHON": str(root / "unavailable")}, *args)
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                return json.loads(proc.stdout)
            summary = run("trace", "--repo", "repo", "--commit", "HEAD", "--out", "job.json",
                          "--log", "job.log", "--ignore-env", "GITHUB_*", "--test", "sh", "worker", "case-b")
            self.assertEqual(summary["exit_code"], 1)
            job = json.loads((root / "job.json").read_text())
            self.assertEqual(set(job["tracked"]), {"worker", "src/input"})
            self.assertIn("src", job["listings"])
            self.assertIn("src/missing", job["absent"])
            self.assertNotIn("created", job["unknown"])
            self.assertEqual(job["incomplete"], [])
            self.assertEqual((root / "job.log").read_text(), "hello\n")
            self.assertFalse((repo / "created").exists())
            if os.environ.get("LIT_BIN"):
                # The job can write directly to stdout, even without a final newline.
                pair = lit(root, {"LC_ALL": "C"}, "parity", "trace", "--repo", "repo", "--commit", "HEAD",
                           "--out", "job.json", "--test", "sh", "-c", "printf first")
                self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
            (root / "units.txt").write_text("case-a\ncase-b\ncase-a\n")
            for flag, args in [
                ("each", ["--workdir", "repo", "--units-file", "units.txt", "--each", "sh 'worker' \"{}\""]),
                ("pattern", ["--repo", "repo", "--pattern", r"^sh worker (case-[ab])$",
                             "--test", "sh", "-c", "sh worker case-a; sh worker case-b"]),
            ]:
                result = run("trace-units", "--out", "units.json", "--log", flag + ".log", *args)
                self.assertEqual((result["units"], result["failed"]), (2, 1))
                self.assertEqual(result["exit_code"], 1)
                bundle = json.loads((root / "units.json").read_text())
                self.assertEqual(set(bundle["units"]), {"case-a", "case-b"})
                for name, record in bundle["units"].items():
                    self.assertEqual(record["exit_code"], int(name == "case-b"))
                    self.assertIn("src/input", record["tracked"])
                    self.assertEqual(record["incomplete"], [])
                self.assertEqual(bundle["listing_children"]["src"], ["input"])
                self.assertEqual(bundle["in_place"], flag == "each")


if __name__ == "__main__":
    unittest.main()
