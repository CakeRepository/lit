"""`lit backout` takes a landed change back out: real Git and test commands, a stand-in for GitHub.

The command is part of the binary only, so this needs LIT_BIN.
"""

import json
import os
from pathlib import Path
import tempfile
import unittest

from e2e_github import FakeGitHub, git, lit

# Passes while the sum of numbers.txt's lines is even, and says so per commit in seen.txt (untracked).
TEST = "echo $LIT_COMMIT >> \"$SEEN\"; test $(awk '{s+=$1} END {print s%2}' numbers.txt) = 0"


@unittest.skipUnless(os.environ.get("LIT_BIN"), "lit backout is part of the binary")
class BackoutTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.github = FakeGitHub(self.root)
        self.addCleanup(self.github.close)
        self.work = self.root / "work"
        git(self.root, "init", "-q", "-b", "main", str(self.work))
        self.seen = self.root / "seen.txt"
        self.found = self.root / "found.json"
        self.good = self.commit({"numbers.txt": "2\n", "other.txt": "a\n"}, "start")

    def commit(self, files, message):
        for name, text in files.items():
            (self.work / name).write_text(text)
        git(self.work, "add", "-A")
        git(self.work, "commit", "-q", "-m", message)
        return git(self.work, "rev-parse", "HEAD")

    def pull(self, number, files, message=None):
        """Land a pull request the way a lit batch does: a merge commit with lit's trailers."""
        base = git(self.work, "rev-parse", "main")
        git(self.work, "checkout", "-q", "-B", f"pr{number}", "main")
        head = self.commit(files, message or f"change {number}")
        git(self.work, "checkout", "-q", "main")
        git(self.work, "merge", "-q", "--no-ff", f"pr{number}", "-m",
            f"Batch PR #{number}\n\nPull-Request: #{number}\nPR-Author: a\nPR-Head: {head}")
        self.assertEqual(git(self.work, "rev-parse", "main^1"), base)
        return git(self.work, "rev-parse", "main")

    def find(self, *extra, good=None, bad="main", test=TEST):
        self.seen.write_text("")
        git(self.work, "checkout", "-q", "main")
        proc = lit(self.work, {"SEEN": str(self.seen)}, "backout", "find", "--good", good or self.good, "--bad", bad,
                   "--test", test, "--out", str(self.found), *extra)
        report = json.loads(proc.stdout) if proc.returncode in (0, 3) else None
        return proc.returncode, report, proc.stderr

    def open(self, *extra):
        git(self.work, "push", "-q", str(self.github.remote), "main:main")
        return lit(self.work, self.github.env(), "backout", "open", str(self.found),
                   "--repository", self.github.repository, *extra)

    def test_it_names_the_pull_request_that_broke_the_tests_and_few_commits_are_tested(self):
        for n in range(1, 8):
            self.pull(n, {f"file{n}.txt": "x\n"})
        culprit = self.pull(8, {"numbers.txt": "3\n"})
        for n in range(9, 17):
            self.pull(n, {f"file{n}.txt": "x\n"})
        code, report, _ = self.find()
        self.assertEqual((code, report["outcome"], report["culprit"], report["pull_request"]), (0, "found", culprit, 8))
        # Twice where it failed, once where it passed, four halvings of 16, and once without the culprit.
        self.assertEqual(len(self.seen.read_text().split()), 8)
        self.assertEqual(git(self.work, "rev-parse", "HEAD"), git(self.work, "rev-parse", "main"))

    def test_the_pull_requests_inside_a_github_merge_of_a_batch_count_one_by_one(self):
        git(self.work, "checkout", "-q", "-b", "batch")
        git(self.work, "checkout", "-q", "main")
        first = self.pull(1, {"a.txt": "x\n"})
        second = self.pull(2, {"numbers.txt": "3\n"})
        git(self.work, "branch", "-f", "batch", "main")
        git(self.work, "reset", "-q", "--hard", self.good)
        git(self.work, "merge", "-q", "--no-ff", "batch", "-m", "Merge pull request #9 from x/batch")
        self.assertNotIn(git(self.work, "rev-parse", "main"), (first, second))
        code, report, _ = self.find()
        self.assertEqual((code, report["culprit"], report["pull_request"]), (0, second, 2))

    def test_an_ordinary_merged_pull_request_is_taken_back_whole(self):
        git(self.work, "checkout", "-q", "-b", "topic")
        self.commit({"a.txt": "x\n"}, "one")
        self.commit({"numbers.txt": "3\n"}, "two")
        git(self.work, "checkout", "-q", "main")
        git(self.work, "merge", "-q", "--no-ff", "topic", "-m", "Merge pull request #5 from x/topic")
        code, report, _ = self.find()
        self.assertEqual((code, report["culprit"], report["pull_request"]), (0, git(self.work, "rev-parse", "main"), 5))

    def test_a_test_that_passes_again_blames_nobody(self):
        self.pull(1, {"a.txt": "x\n"})
        flag = self.root / "flag"
        code, report, _ = self.find(test=f"test -e {flag} || {{ touch {flag}; exit 1; }}")
        self.assertEqual((code, report["outcome"]), (3, "flaky"))
        self.assertNotIn("culprit", report)

    def test_a_test_that_also_fails_on_the_last_good_commit_blames_nobody(self):
        self.pull(1, {"a.txt": "x\n"})
        code, report, _ = self.find(test="exit 1")
        self.assertEqual((code, report["outcome"]), (3, "older"))

    def test_a_culprit_that_later_changes_build_on_is_named_and_left(self):
        culprit = self.pull(1, {"numbers.txt": "3\n"})
        self.pull(2, {"numbers.txt": "5\n"})
        code, report, _ = self.find()
        self.assertEqual((code, report["outcome"], report["culprit"]), (3, "conflict", culprit))
        self.assertEqual(self.open().returncode, 2)

    def test_failing_without_the_culprit_too_takes_nothing_back(self):
        self.pull(1, {"numbers.txt": "3\n"})
        self.pull(2, {"more.txt": "x\n"})
        code, report, _ = self.find(test=TEST + " && test ! -e more.txt")
        self.assertEqual((code, report["outcome"], report["pull_request"]), (3, "remains", 1))

    def test_a_missing_command_is_an_error_and_no_verdict(self):
        self.pull(1, {"a.txt": "x\n"})
        code, _, error = self.find(test="no-such-command")
        self.assertEqual(code, 2)
        self.assertIn("could not run", error)

    def test_uncommitted_changes_are_kept(self):
        self.pull(1, {"a.txt": "x\n"})
        (self.work / "a.txt").write_text("mine\n")
        code, _, error = self.find()
        self.assertEqual((code, (self.work / "a.txt").read_text()), (2, "mine\n"))
        self.assertIn("uncommitted", error)

    def test_history_cannot_replace_untracked_ignored_or_nested_files(self):
        good = self.commit({"local": "old", "ignored": "old", "nested": "old"}, "historical files")
        for name in ("local", "ignored", "nested"):
            (self.work / name).unlink()
        culprit = self.pull(9, {"numbers.txt": "3\n"})
        (self.work / ".git/info/exclude").write_text("ignored\n")
        (self.work / "nested").mkdir()
        files = [self.work / name for name in ("local", "ignored", "nested/data")]
        for path in files:
            path.write_bytes(b"local data\x00")
        code, report, err = self.find(good=good)
        self.assertEqual(code, 0, err)
        self.assertEqual(report["culprit"], culprit)
        self.assertEqual([p.read_bytes() for p in files], [b"local data\x00"] * 3)
        self.assertEqual(git(self.work, "symbolic-ref", "HEAD"), "refs/heads/main")
        self.assertEqual(git(self.work, "rev-parse", "HEAD"), culprit)

    def test_each_trial_starts_from_only_its_commit(self):
        culprit = self.pull(1, {"numbers.txt": "3\n"})
        (self.work / "private").write_text("caller only")
        code, report, err = self.find(test=(
            'test "$(git rev-parse HEAD)" = "$LIT_COMMIT" && test -z "$(git remote)" '
            '&& test ! -e private && test ! -e prior || exit 127; '
            'pwd >> "$SEEN"; touch prior; test "$(cat numbers.txt)" = 2'))
        self.assertEqual(code, 0, err)
        self.assertEqual(report["culprit"], culprit)
        paths = self.seen.read_text().splitlines()
        self.assertEqual(len(set(paths)), 4)
        self.assertFalse(any(Path(p).exists() for p in paths))
        self.assertFalse((self.work / "prior").exists())

    @unittest.skipUnless(os.name == "posix", "requires POSIX signal reporting")
    def test_an_interrupted_trial_leaves_the_callers_branch_and_index_alone(self):
        self.pull(1, {"numbers.txt": "3\n"})
        index = self.work / ".git/index"
        before = index.read_bytes()
        # Simulate a test runner modifying tracked files before it stops.
        run = lit(self.work, {"SEEN": str(self.seen)}, "backout", "find", "--good", self.good,
                  "--bad", "main", "--test", 'pwd > "$SEEN"; echo changed > numbers.txt; git add numbers.txt; kill -TERM $$')
        self.assertEqual(run.returncode, 2)
        self.assertIn("killed", run.stderr)
        self.assertEqual(git(self.work, "symbolic-ref", "HEAD"), "refs/heads/main")
        self.assertEqual((self.work / "numbers.txt").read_text(), "3\n")
        self.assertEqual(index.read_bytes(), before)
        self.assertFalse(Path(self.seen.read_text().strip()).exists())

    def test_nested_workdir_in_a_linked_checkout_preserves_detached_head(self):
        (self.work / "pkg").mkdir()
        good = self.commit({"pkg/value": "2\n"}, "subproject")
        bad = self.pull(1, {"pkg/value": "3\n"})
        linked = self.root / "linked tree"
        git(self.work, "worktree", "add", "--quiet", "--detach", str(linked), good)
        run = lit(self.root, {}, "backout", "find", "--workdir", str(linked / "pkg"), "--good", good,
                  "--bad", bad, "--test", 'test "$(cat value)" = 2')
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(json.loads(run.stdout)["culprit"], bad)
        self.assertEqual(git(linked, "rev-parse", "HEAD"), good)
        self.assertEqual(git(linked, "branch", "--show-current"), "")

    def test_a_missing_subproject_is_an_error_not_a_failing_test(self):
        (self.work / "pkg").mkdir()
        bad = self.pull(1, {"pkg/value": "3\n"})
        run = lit(self.root, {}, "backout", "find", "--workdir", str(self.work / "pkg"),
                  "--good", self.good, "--bad", bad, "--test", "exit 1")
        self.assertEqual(run.returncode, 2)
        self.assertEqual((self.work / "pkg/value").read_text(), "3\n")
        self.assertEqual(git(self.work, "branch", "--show-current"), "main")

    @unittest.skipUnless(os.name == "posix", "requires symlinks in the checkout")
    def test_a_historical_symlink_does_not_redirect_the_test_directory(self):
        target = self.root / "elsewhere"
        target.mkdir()
        (self.work / "pkg").symlink_to(target, target_is_directory=True)
        good = self.commit({}, "earlier layout")
        (self.work / "pkg").unlink()
        (self.work / "pkg").mkdir()
        bad = self.pull(1, {"pkg/value": "3\n"})
        run = lit(self.root, {"SEEN": str(self.seen)}, "backout", "find", "--workdir", str(self.work / "pkg"),
                  "--good", good, "--bad", bad, "--test", 'pwd >> "$SEEN"; exit 1')
        self.assertEqual(run.returncode, 2)
        self.assertIn("redirected", run.stderr)
        self.assertEqual(len(self.seen.read_text().splitlines()), 2)
        self.assertNotIn(str(target), self.seen.read_text())

    def test_staged_work_stays_staged_and_the_command_does_not_run(self):
        self.pull(1, {"a.txt": "new\n"})
        (self.work / "a.txt").write_text("staged\n")
        git(self.work, "add", "a.txt")
        code, _, err = self.find()
        self.assertEqual(code, 2)
        self.assertIn("uncommitted", err)
        self.assertEqual(git(self.work, "show", ":a.txt"), "staged")
        self.assertEqual(self.seen.read_text(), "")

    def test_git_environment_cannot_redirect_the_trial_checkout(self):
        bad = self.pull(1, {"numbers.txt": "3\n"})
        for name, path in (("GIT_WORK_TREE", self.work), ("GIT_DIR", self.work / ".git"),
                           ("GIT_INDEX_FILE", self.work / ".git/index")):
            with self.subTest(name=name):
                proc = lit(self.work, {name: str(path)}, "backout", "find", "--good", self.good,
                           "--bad", bad, "--test", "exit 0")
                self.assertEqual(proc.returncode, 2)
                self.assertIn(name, proc.stderr)
        self.assertEqual(git(self.work, "branch", "--show-current"), "main")

    def test_open_pushes_the_reversal_of_that_change_alone_and_asks_for_a_review_like_any_other(self):
        culprit = self.pull(1, {"numbers.txt": "3\n", "new.txt": "x\n"})
        self.assertEqual(self.find()[0], 0)
        self.pull(2, {"other.txt": "b\n"})  # main moved on while the culprit was looked for
        tip = git(self.work, "rev-parse", "main")
        proc = self.open("--label", "lit-ready")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.strip(), "https://github.com/example/app/pull/100")
        head = f"lit/backout/1-{culprit[:12]}"
        row = self.github.drafts[head]
        self.assertEqual((row["title"], row["base"], row["draft"]), ("Back out pull request #1", "main", False))
        self.assertIn("takes #1 back out", row["body"])
        pushed = self.github.ref(f"refs/heads/{head}")
        remote = self.github.remote
        self.assertEqual(git(remote, "rev-parse", f"{pushed}^"), tip)
        self.assertEqual(git(remote, "show", f"{pushed}:numbers.txt"), "2")
        self.assertEqual(git(remote, "show", f"{pushed}:other.txt"), "b")
        self.assertNotIn("new.txt", git(remote, "ls-tree", "--name-only", pushed))
        self.assertIn(f"Backs-Out: {culprit}", git(remote, "log", "-1", "--format=%B", pushed))
        self.assertEqual(self.github.labels, {100: ["lit-ready"]})
        self.assertEqual([n for n, _ in self.github.comments], [1])
        # The same report again finds the pull request and changes nothing.
        writes = [c for c in self.github.calls if c[0] == "POST"]
        self.assertEqual(self.open("--label", "lit-ready").stdout, proc.stdout)
        self.assertEqual([c for c in self.github.calls if c[0] == "POST"], writes)

    def test_open_believes_only_what_really_landed(self):
        culprit = self.pull(1, {"numbers.txt": "3\n"})
        self.assertEqual(self.find()[0], 0)
        report = json.loads(self.found.read_text())
        elsewhere = git(self.work, "rev-parse", "pr1")
        for change in (dict(culprit=elsewhere), dict(culprit=self.good), dict(culprit="main"), dict(bad=elsewhere)):
            with self.subTest(change):
                self.found.write_text(json.dumps({**report, **change}))
                self.assertEqual(self.open().returncode, 2)
        self.assertEqual(self.github.drafts, {})
        self.assertIsNone(self.github.ref(f"refs/heads/lit/backout/1-{culprit[:12]}"))

    def as_it_is(self, number, fork, *files):
        """Land a pull request that left main at fork and merged main into itself since, without a merge of its own."""
        git(self.work, "checkout", "-q", "-B", f"pr{number}", fork)
        for n, changed in enumerate(files):
            self.commit(changed, f"part {n}")
        git(self.work, "merge", "-q", "--no-ff", "main", "-m", f"Merge branch 'main' into pr{number}")
        git(self.work, "checkout", "-q", "main")
        git(self.work, "merge", "-q", "--ff-only", f"pr{number}")
        return git(self.work, "rev-parse", "main")

    def tips(self, *commits):
        path = self.root / "tips.txt"
        path.write_text("".join(f"{c}\n" for c in reversed(commits)))
        return "--tips", str(path)

    def test_a_pull_request_that_landed_as_it_is_after_the_culprit_does_not_hide_it(self):
        culprit = self.pull(1, {"numbers.txt": "3\n"})
        code, report, _ = self.find()
        self.assertEqual((code, report["culprit"]), (0, culprit))
        last = self.as_it_is(2, self.good, {"more.txt": "x\n"})
        self.assertEqual(git(self.work, "rev-parse", "main^2"), culprit)
        refused = self.open()
        self.assertEqual(refused.returncode, 2)
        self.assertIn("first-parent line", refused.stderr)
        # A commit that main never pointed at is no landing, whoever names it.
        self.assertEqual(self.open(*self.tips(self.good, last)).returncode, 2)
        self.assertEqual(self.github.drafts, {})
        opened = self.open(*self.tips(self.good, culprit, last))
        self.assertEqual(opened.returncode, 0, opened.stderr)
        head = git(self.github.remote, "rev-parse", f"refs/heads/lit/backout/1-{culprit[:12]}")
        self.assertEqual(git(self.github.remote, "show", f"{head}:numbers.txt"), "2")
        self.assertEqual(git(self.github.remote, "show", f"{head}:more.txt"), "x")

    def test_a_culprit_that_landed_as_it_is_is_taken_back_whole(self):
        first = self.pull(1, {"a.txt": "x\n"})
        culprit = self.as_it_is(2, self.good, {"numbers.txt": "3\n"}, {"more.txt": "x\n"})
        last = self.pull(3, {"b.txt": "x\n"})
        code, report, error = self.find(*self.tips(self.good, first, culprit, last))
        self.assertEqual((code, report and report["culprit"]), (0, culprit), error)
        self.assertNotIn("pull_request", report)
        opened = self.open(*self.tips(self.good, first, culprit, last), "--dry-run")
        self.assertIn(f"Back out {culprit[:12]}", opened.stdout)
        opened = self.open(*self.tips(self.good, first, culprit, last))
        self.assertEqual(opened.returncode, 0, opened.stderr)
        head = git(self.github.remote, "rev-parse", f"refs/heads/lit/backout/{culprit[:12]}")
        names = git(self.github.remote, "ls-tree", "--name-only", head).split()
        self.assertEqual((names, git(self.github.remote, "show", f"{head}:numbers.txt")),
                         (["a.txt", "b.txt", "numbers.txt", "other.txt"], "2"))

    def test_partial_tips_cannot_combine_a_bad_landing_with_a_later_innocent_one(self):
        first = self.pull(1, {"numbers.txt": "3\n"})
        last = self.as_it_is(2, self.good, {"unrelated.txt": "keep\n"})
        code, report, error = self.find(*self.tips(self.good, last))
        self.assertEqual((code, report), (2, None), error)
        self.assertIn("--tips", error)
        self.assertEqual(self.seen.read_text(), "")
        self.assertFalse(self.found.exists())
        code, report, error = self.find(*self.tips(self.good, first, last))
        self.assertEqual((code, report["culprit"], report["before"]), (0, first, self.good), error)

    def test_losing_an_intermediate_tip_after_find_cannot_widen_the_backout(self):
        first = self.pull(1, {"unrelated.txt": "keep\n"})
        last = self.as_it_is(2, self.good, {"numbers.txt": "3\n"})
        self.assertEqual(self.find(*self.tips(self.good, first, last))[0], 0)
        self.assertEqual(self.open(*self.tips(self.good, last)).returncode, 2)
        self.assertEqual(self.github.drafts, {})
        self.assertEqual(self.open(*self.tips(self.good, first, last)).returncode, 0)

    def test_empty_or_truncated_tips_do_not_fall_back_to_first_parents(self):
        last = self.pull(1, {"numbers.txt": "3\n"})
        for tips in ((), (self.good,), (last,)):
            with self.subTest(tips=tips):
                code, report, error = self.find(*self.tips(*tips))
                self.assertEqual((code, report), (2, None), error)
                self.assertIn("--tips", error)
                self.assertFalse(self.found.exists())

    def test_a_report_cannot_select_a_different_parent_or_drop_it_with_tips(self):
        first = self.pull(1, {"unrelated.txt": "keep\n"})
        last = self.pull(2, {"numbers.txt": "3\n"})
        tips = self.tips(self.good, first, last)
        _, report, _ = self.find(*tips)
        for parent in (self.good, "HEAD", None):
            self.found.write_text(json.dumps({**report, "before": parent}))
            self.assertEqual(self.open(*tips).returncode, 2)
        legacy = {k: v for k, v in report.items() if k != "before"}
        self.found.write_text(json.dumps(legacy))
        self.assertEqual(self.open(*tips).returncode, 2)
        self.assertEqual(self.github.drafts, {})
        # Released reports without a parent are still usable in first-parent mode.
        self.assertEqual(self.open("--dry-run").returncode, 0)

    def test_tips_can_still_expand_named_landings_inside_a_batch(self):
        first = self.pull(1, {"numbers.txt": "3\n"})
        last = self.pull(2, {"unrelated.txt": "keep\n"})
        code, report, error = self.find(*self.tips(self.good, last))
        self.assertEqual((code, report["culprit"], report["before"]), (0, first, self.good), error)


    def test_a_gap_in_an_unnamed_linear_history_needs_more_evidence(self):
        first = self.commit({"unrelated.txt": "keep\n"}, "one")
        last = self.commit({"numbers.txt": "3\n"}, "two")
        code, report, error = self.find(*self.tips(self.good, last))
        self.assertEqual((code, report), (2, None), error)
        self.assertIn("--tips", error)
        self.assertFalse(self.found.exists())
        code, report, error = self.find(*self.tips(self.good, first, last))
        self.assertEqual((code, report["culprit"], report["before"]), (0, last, first), error)

    def test_tips_are_full_commit_ids(self):
        self.pull(1, {"numbers.txt": "3\n"})
        code, _, error = self.find(*self.tips("main"))
        self.assertEqual(code, 2)
        self.assertIn("not a full commit ID", error)

    def test_a_dry_run_writes_nothing(self):
        self.pull(1, {"numbers.txt": "3\n"})
        self.assertEqual(self.find()[0], 0)
        proc = self.open("--dry-run")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Back out pull request #1", proc.stdout)
        self.assertEqual(self.github.drafts, {})

    def test_a_backout_is_never_taken_back(self):
        self.pull(1, {"numbers.txt": "3\n"})
        second = self.pull(2, {"numbers.txt": "2\n"}, f"Back out pull request #1\n\nBacks-Out: {self.good}")
        code, report, _ = self.find(good=git(self.work, "rev-parse", "main^1"), test="! ( " + TEST + " )")
        self.assertEqual((code, report["outcome"], report["culprit"]), (3, "backout", second))

    def test_a_good_commit_off_the_line_of_landings_is_an_error(self):
        git(self.work, "checkout", "-q", "-b", "side")
        side = self.commit({"side.txt": "x\n"}, "side")
        git(self.work, "checkout", "-q", "main")
        self.pull(1, {"numbers.txt": "3\n"})
        code, _, error = self.find(good=side)
        self.assertEqual(code, 2)
        self.assertIn("first-parent", error)


if __name__ == "__main__":
    unittest.main()
