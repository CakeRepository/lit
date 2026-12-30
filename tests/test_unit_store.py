import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import json

from concurrent_merge.unit_store import batch_failures, cached_units, slowest, unit_path

TEST = """import os, sys
open(os.environ["LIT_TEST_MARKER"], "a").write("{name}\\n")
sys.exit(0 if "ok" in open("src/{name}.py").read() else 1)
"""


def traced():
    try:
        status = Path("/proc/self/status").read_text()
    except OSError:
        return False
    return any(l.split()[1:] != ["0"] for l in status.splitlines() if l.startswith("TracerPid:"))


@unittest.skipUnless(shutil.which("strace") and not traced(), "needs strace and no outer tracer")
class UnitStoreTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.work, self.store, self.marker = root / "work", root / "store", root / "marker"
        self.git("init", "-q", "-b", "main", str(self.work), cwd=root)
        files = {"README.md": "x\n"}
        for name in ("a", "b"):
            files[f"src/{name}.py"] = "ok\n"
            files[f"tests/test_{name}.py"] = TEST.format(name=name)
        self.commit(files)
        env = patch.dict(os.environ, {"LIT_TEST_MARKER": str(self.marker)})
        env.start()
        self.addCleanup(env.stop)

    def git(self, *args, cwd=None):
        subprocess.run(
            ["git", "-c", "user.name=T", "-c", "user.email=t@localhost", *args],
            cwd=cwd or self.work, check=True, capture_output=True,
        )

    def commit(self, files):
        for path, text in files.items():
            target = self.work / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "change")

    def run_units(self, **kw):
        self.marker.write_text("")
        result = cached_units(
            self.work, "unit", self.store, [sys.executable, "{}"],
            discover=["tests/test_*.py"], log=os.devnull, **kw,
        )
        return result, sorted(self.marker.read_text().split())

    def test_partition_uses_the_global_position_even_after_a_remote_miss(self):
        self.run_units()
        a, b = "tests/test_a.py", "tests/test_b.py"
        self.commit({"src/a.py": "ok again\n"})
        draws = iter([0.9, 0.05])
        result, ran = self.run_units(mode="enforce", partition=(2, 2), partition_groups=[[a], [b]],
                                     audit_rate=0.1, rng=draws.__next__)
        self.assertEqual((result["predicted_reusable"], result["audited"], ran), (1, 1, ["b"]))
        self.assertEqual(list(draws), [])

    def test_shadow_runs_everything_and_scores_each_skip(self):
        first, ran = self.run_units()
        self.assertEqual((first["predicted_reusable"], ran), (0, ["a", "b"]))
        self.commit({"src/b.py": "ok again\n"})
        second, ran = self.run_units()
        self.assertEqual(ran, ["a", "b"])
        self.assertEqual(second["predicted_reusable"], 1)
        self.assertEqual(second["unsound"], [])
        self.assertEqual(second["first_reasons"], {"changed": 1, "reusable": 1})

    def test_affected_by_names_only_what_the_change_itself_touches(self):
        a, b, c = (f"tests/test_{n}.py" for n in "abc")
        self.run_units()
        # The branch moves on: a's record is stale, but not because of the change below.
        self.commit({"src/a.py": "ok on main\n"})
        base = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=self.work, text=True).strip()
        plan, ran = self.run_units(mode="plan", affected_by=base)
        self.assertEqual((plan["affected"], ran), ({}, []))
        self.assertEqual(list(plan["decisions"]), [a])
        self.commit({"src/b.py": "ok, changed\n", c: TEST.format(name="b")})
        plan, ran = self.run_units(mode="plan", affected_by=base)
        self.assertEqual(plan["affected"], {
            b: [dict(kind="changed", path="src/b.py")], c: [dict(kind="new")]})
        self.assertEqual((sorted(plan["decisions"]), ran, plan["affected_by"]), ([a, b, c], [], base))
        with self.assertRaisesRegex(ValueError, "Only plan"):
            self.run_units(mode="enforce", affected_by=base)

    def test_disproved_unit_ignores_late_writer_and_preserves_a_newer_recovery(self):
        from concurrent_merge import unit_store

        a, b = "tests/test_a.py", "tests/test_b.py"
        self.commit({a: 'import os\nraise SystemExit(int(os.environ["OUTCOME"]))\n'})
        options = dict(ignore_env=["OUTCOME"])
        trace = unit_store.trace_units

        def overlap(*args, **kwargs):
            pending = trace(*args, **kwargs)
            # The older pass publishes last, after another trace has both
            # refuted the original and recorded a fresh recovery.
            with patch.object(unit_store, "trace_units", trace):
                with patch.dict(os.environ, OUTCOME="7"):
                    failed, _ = self.run_units(**options)
                    self.assertEqual(failed["unsound"], [a])
                    self.assertIsNone(unit_store.stored(self.store / "unit", a))
                    plan, _ = self.run_units(mode="plan", **options)
                    self.assertEqual(plan["reusable"], [b])
                    self.assertEqual(plan["decisions"][a]["reasons"], [{"kind": "disproved"}])
                recovery, _ = self.run_units(mode="enforce", **options)
                self.assertEqual((recovery["ran"], recovery["reused"]), (1, 1))
                recovered.append(unit_store.stored(self.store / "unit", a))
            return pending

        recovered = []
        with patch.dict(os.environ, OUTCOME="0"):
            self.run_units(**options)
            with patch.object(unit_store, "trace_units", side_effect=overlap):
                self.run_units(**options)
            self.assertIsNotNone(recovered[0])
            self.assertEqual(unit_store.stored(self.store / "unit", a), recovered[0])
            self.assertEqual(self.run_units(mode="enforce", **options)[0]["reused"], 2)

    def test_later_trace_error_does_not_undo_a_disproved_prediction(self):
        from concurrent_merge import footprint

        a, b = "tests/test_a.py", "tests/test_b.py"
        self.commit({a: 'import os\nraise SystemExit(int(os.environ["OUTCOME"]))\n'})
        options = dict(ignore_env=["OUTCOME"])
        trace = footprint.run_traced

        def interrupt(*args, **kwargs):
            if args[1][-1] == b:
                raise OSError("later trace unavailable")
            return trace(*args, **kwargs)

        for mode in ("shadow", "enforce"):
            with self.subTest(mode=mode), patch.dict(os.environ, OUTCOME="0"):
                self.run_units(**options)
                ledger = self.store / "unit/ledger.jsonl"
                before = ledger.read_bytes()
                with patch.dict(os.environ, OUTCOME="1"), patch.object(footprint, "run_traced", interrupt):
                    with self.assertRaisesRegex(OSError, "later trace"):
                        self.run_units(mode=mode, audit_rate=1, **options)
                self.assertEqual(ledger.read_bytes(), before)
                plan, _ = self.run_units(mode="plan", **options)
                self.assertEqual(plan["reusable"], [b])
                self.assertEqual(plan["decisions"][a]["reasons"], [{"kind": "disproved"}])
                recovery, _ = self.run_units(mode="enforce", **options)
                self.assertEqual((recovery["ran"], recovery["reused"]), (1, 1))

    def test_shard_workers_ignore_only_their_declared_environment_differences(self):
        with patch.dict(os.environ, {"WORKER_NUMBER": "1", "TEST_CONFIG": "old"}):
            self.run_units()
            os.environ["WORKER_NUMBER"] = "2"
            opts = dict(mode="enforce", shards=2, shard=1, audit_rate=0, ignore_env=["WORKER_NUMBER"])
            hit, ran = self.run_units(**opts)
            self.assertEqual(ran, [])
            self.assertEqual(hit["shard_reused"], 1)
            os.environ["TEST_CONFIG"] = "new"
            miss, ran = self.run_units(**opts)
            self.assertEqual(len(ran), 1)
            self.assertEqual(miss["shard_reused"], 0)
            self.assertEqual(miss["shard_plan"], hit["shard_plan"])
            self.assertEqual(miss["first_reasons"], {"environment": 2})

    def test_shard_receipts_validate_real_reuse_and_reject_inconsistent_evidence(self):
        from concurrent_merge.check_shards import check_shards
        self.run_units()
        units = ["tests/test_a.py", "tests/test_b.py"]
        commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=self.work, text=True).strip()
        scope = dict(job="unit", commit=commit, mode="enforce",
                     shards=3, run="warm.2", units=units, pinned=units)
        rows = [self.run_units(mode="enforce", audit_rate=0, shard_run="warm.2",
                               pinned=units, shards=3, shard=i)[0] for i in range(3)]
        self.assertEqual([r["shard_reused"] for r in rows], [2, 0, 0])
        result = check_shards(reversed(rows), **scope)
        self.assertEqual((result["ran"], result["reused"]), (0, 2))
        # Empty workers still have to report.
        for incomplete in (rows[:-1], [rows[0], rows[1], rows[1]]):
            with self.assertRaises(ValueError):
                check_shards(incomplete, **scope)
        for changes in (
            dict(commit="0" * 40), dict(job="other"), dict(mode="shadow"), dict(run="other"),
            dict(shards=2), dict(units=[]), dict(units=units + units), dict(units=["a", "b"]),
            dict(pinned=[]),
        ):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                check_shards(rows, **{**scope, **changes})
        for change in (
            dict(shard="0/3"), dict(shard="01/3"), dict(shard="4/3"), dict(shard_plan=None),
            dict(shard_plan="0" * 64), dict(shard_run=None), dict(shard_reused=True),
            dict(shard_reused=1), dict(ran=-1), dict(exit_code=False), dict(failed=["a"]),
            dict(unsound=["a"]), dict(failed_reads={"a": {}}), dict(shard_executed=[units[0]]),
            dict(shard_skipped=[units[0]] * 2), dict(shard_skipped=["other", units[0]]),
            dict(reusable=[units[0]]), dict(decisions={units[1]: {}}), dict(audited=1),
            dict(units=1), dict(batch={"files": 2}),
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                check_shards([{**rows[0], **change}, *rows[1:]], **scope)

    def test_failed_audit_is_only_reported_after_checking_all_workers(self):
        from concurrent_merge.check_shards import ShardFailures, check_shards

        self.run_units()
        units = ["tests/test_a.py", "tests/test_b.py"]
        rows = [self.run_units(mode="enforce", audit_rate=1, shard_run="audit",
                               shards=2, shard=i)[0] for i in range(2)]
        scope = dict(job="unit", commit=rows[0]["commit"], mode="enforce", shards=2,
                     run="audit", units=units)
        for row in rows:
            failed, = row["shard_executed"]
            row.update(exit_code=1, failed=[failed], unsound=[failed], failed_reads={failed: {}})
        with self.assertRaises(ShardFailures) as raised:
            check_shards(reversed(rows), **scope)
        self.assertEqual(raised.exception.report["failed"], units)
        self.assertEqual(raised.exception.report["unsound"], units)
        for change in (dict(unsound=[]), dict(exit_code=True),
                       dict(batch=dict(files=1, exit_code=0, traced_after=False, traced=0)),
                       dict(shard_plan="0" * 64), dict(failed_reads={"other": {}})):
            with self.subTest(change=change):
                with self.assertRaises(ValueError) as error:
                    check_shards([rows[0], {**rows[1], **change}], **scope)
                self.assertNotIsInstance(error.exception, ShardFailures)

    def test_shard_receipts_are_opt_in_and_require_execution(self):
        from concurrent_merge.check_shards import check_shards
        legacy, _ = self.run_units(mode="enforce")
        self.assertNotIn("shard_run", legacy)
        self.assertNotIn("shard_executed", legacy)
        for opts in (dict(mode="plan"), dict(batch=["true"])):
            with self.assertRaises(ValueError):
                self.run_units(shard_run="worker", **opts)
        for invalid in ("", ".bad", "a\nb", "two words", "a" * 129):
            with self.assertRaises(ValueError):
                self.run_units(shard_run=invalid)
        row, ran = self.run_units(mode="enforce", shard_run="single", audit_rate=1)
        self.assertEqual(ran, ["a", "b"])
        scope = dict(job="unit", commit=row["commit"], run="single", shards=1, mode="enforce",
                     units=["tests/test_a.py", "tests/test_b.py"])
        self.assertEqual(check_shards([row], **scope)["ran"], 2)
        self.assertFalse((self.store / "unit/shards").exists())
        with self.assertRaises(ValueError):
            check_shards([legacy], **scope)

    def test_shard_audit_draws_do_not_move_when_an_earlier_miss_becomes_a_hit(self):
        self.run_units()
        unit_path(self.store / "unit", "tests/test_a.py").unlink()

        def run(shard):
            return self.run_units(mode="enforce", audit_rate=0.5, rng=iter([0.75, 0.25]).__next__,
                                  shard=shard, shards=2, pinned=["tests/test_a.py"])

        first, ran = run(0)
        self.assertEqual(ran, ["a"])
        self.assertEqual(first["reusable"], ["tests/test_b.py"])
        self.assertEqual(first["audited"], 1)
        second, ran = run(1)
        self.assertEqual(ran, ["b"])
        self.assertEqual(second["predicted_reusable"], 2)
        self.assertEqual(second["audited"], 1)
        self.assertEqual(first["shard_plan"], second["shard_plan"])
        self.assertEqual(first["shard_reused"] + second["shard_reused"], 0)
        self.assertEqual(second["reused"], 1)

        warm = [self.run_units(mode="enforce", audit_rate=0, shard=i, shards=2)[0] for i in range(2)]
        self.assertEqual(sum(r["ran"] for r in warm), 0)
        self.assertEqual(sum(r["shard_reused"] for r in warm), 2)

    def test_partial_audit_does_not_replace_the_whole_reuse_prediction(self):
        self.run_units()
        for name, seconds in (("tests/test_a.py", 40.5), ("tests/test_b.py", 1.25)):
            path = unit_path(self.store / "unit", name)
            record = json.loads(path.read_text())
            record["units"][name]["seconds"] = seconds
            path.write_text(json.dumps(record))

        plan, _ = self.run_units(mode="plan")
        self.assertEqual(plan["seconds_predicted_reusable"], 41.8)
        row, ran = self.run_units(mode="enforce", audit_rate=0.5, rng=iter([0.9, 0.1]).__next__)
        self.assertEqual(ran, ["b"])
        self.assertEqual((row["predicted_reusable"], row["reused"], row["audited"]), (2, 1, 1))
        self.assertEqual(row["seconds_predicted_reusable"], plan["seconds_predicted_reusable"])

    def test_enforce_runs_only_changed_new_and_audited_files(self):
        self.run_units()
        self.commit({"src/a.py": "bad\n", "tests/test_c.py": TEST.format(name="b")})
        result, ran = self.run_units(mode="enforce")
        self.assertEqual(ran, ["a", "b"])  # test_c reads src/b.py and writes "b"
        self.assertEqual(result["failed"], ["tests/test_a.py"])
        self.assertIn("src/a.py", result["failed_reads"]["tests/test_a.py"]["tracked"])
        self.assertEqual(result["exit_code"], 1)
        self.assertEqual(result["reused"], 1)
        again, ran = self.run_units(mode="enforce")
        self.assertEqual(ran, ["a"])  # a failing file never gets a footprint
        audited, ran = self.run_units(mode="enforce", audit_rate=1.0)
        self.assertEqual(ran, ["a", "b", "b"])
        self.assertEqual((audited["audited"], audited["reused"]), (2, 0))


    def batch(self):
        loop = 'for f; do "$0" "$f" >> "$LIT_TEST_MARKER.batch" || s=1; done; exit ${s:-0}'
        return ["sh", "-c", loop.replace('"$0"', '"' + sys.executable + '"'), "sh", "{}"]

    def test_batch_runs_what_must_run_in_one_untraced_command(self):
        self.run_units()
        self.commit({"src/a.py": "ok, changed\n", "tests/test_c.py": TEST.format(name="c"),
                     "src/c.py": "ok\n"})
        result, ran = self.run_units(mode="enforce", batch=self.batch())
        self.assertEqual(ran, ["a", "c"])
        self.assertEqual((result["ran"], result["reused"], result["exit_code"]), (2, 1, 0))
        self.assertEqual(result["batch"]["files"], 2)
        self.assertFalse(result["batch"]["traced_after"])
        # Files run in a batch keep no record, so they run again next time.
        again, ran = self.run_units(mode="enforce", batch=self.batch())
        self.assertEqual(ran, ["a", "c"])

    def test_a_failed_batch_reruns_its_files_traced_for_blame(self):
        self.run_units()
        self.commit({"src/a.py": "bad\n"})
        result, ran = self.run_units(mode="enforce", batch=self.batch())
        self.assertEqual(ran, ["a", "a"])
        self.assertEqual(result["failed"], ["tests/test_a.py"])
        self.assertIn("src/a.py", result["failed_reads"]["tests/test_a.py"]["tracked"])
        self.assertTrue(result["batch"]["traced_after"])
        self.assertEqual(result["exit_code"], 1)

    def bun_batch(self, always_fail=""):
        # Prints what bun prints outside a terminal: a file's path and a colon only before its failures, then a summary.
        loop = ('for f; do if "$0" "$f" && [ "$f" != "' + always_fail + '" ]; then :; '
                'else printf "%s:\\n(fail) t\\n" "$f"; s=1; fi; done; '
                'printf "Ran %d tests across %d files. [1.00ms]\\n" $# $#; exit ${s:-0}')
        return ["sh", "-c", loop.replace('"$0"', '"' + sys.executable + '"'), "sh", "{}"]

    def bun_units(self, **kw):
        if not (self.work / "tests/a.test.ts").exists():
            self.commit({f"tests/{n}.test.ts": TEST.format(name=n) for n in ("a", "b")})
        self.marker.write_text("")
        result = cached_units(
            self.work, "unit", self.store, [sys.executable, "{}"],
            discover=["tests/*.test.ts"], log=os.devnull, mode="enforce", **kw,
        )
        return result, sorted(self.marker.read_text().split())

    def test_a_failed_bun_batch_traces_only_the_files_bun_names(self):
        self.commit({"src/a.py": "bad\n"})
        result, ran = self.bun_units(batch=self.bun_batch(), batch_report="bun")
        self.assertEqual(ran, ["a", "a", "b"])  # a and b in the batch, then only a traced
        self.assertEqual(result["failed"], ["tests/a.test.ts"])
        self.assertIn("src/a.py", result["failed_reads"]["tests/a.test.ts"]["tracked"])
        self.assertEqual((result["ran"], result["batch"]["traced"], result["exit_code"]), (2, 1, 1))

    def test_a_file_bun_named_that_passes_alone_counts_as_passed(self):
        result, ran = self.bun_units(batch=self.bun_batch("tests/a.test.ts"), batch_report="bun")
        self.assertEqual(ran, ["a", "a", "b"])
        self.assertEqual((result["failed"], result["exit_code"], result["ran"]), ([], 0, 2))

    def test_without_a_bun_summary_or_report_every_file_is_traced(self):
        self.commit({"src/a.py": "bad\n"})
        result, ran = self.bun_units(batch=self.batch(), batch_report="bun")  # no summary line
        self.assertEqual(ran, ["a", "a", "b", "b"])
        self.assertEqual(result["batch"]["traced"], 2)
        self.commit({"src/b.py": "ok, changed\n"})  # b's traced pass left a record
        result, ran = self.bun_units(batch=self.bun_batch())  # no batch_report
        self.assertEqual(ran, ["a", "a", "b", "b"])
        self.assertEqual(result["failed"], ["tests/a.test.ts"])

    def test_a_merge_of_two_passing_sides_runs_only_what_read_both(self):
        both = """import os, sys
open(os.environ["LIT_TEST_MARKER"], "a").write("ab\\n")
sys.exit(0 if all("ok" in open(f"src/{n}.py").read() for n in "ab") else 1)
"""
        self.commit({"tests/test_ab.py": both})
        self.run_units()                      # main's records at the base
        pr_store = Path(self.tmp.name) / "pr-store"
        shutil.copytree(self.store, pr_store)
        self.git("checkout", "-q", "-b", "pr")
        self.commit({"src/a.py": "ok from the pr\n"})
        self.marker.write_text("")
        cached_units(self.work, "unit", pr_store, [sys.executable, "{}"],
                     discover=["tests/test_*.py"], log=os.devnull, mode="enforce")
        self.git("checkout", "-q", "main")
        self.commit({"src/b.py": "ok from main\n"})
        self.run_units(mode="enforce")        # main's own run records b and ab
        self.git("merge", "-q", "--no-edit", "pr")
        alone, _ = self.run_units(mode="plan", host=False)
        self.assertEqual(sorted(alone["decisions"]), ["tests/test_a.py", "tests/test_ab.py"])
        proved, ran = self.run_units(mode="plan", host=False, proofs=[pr_store])
        self.assertEqual(ran, [])
        self.assertEqual(sorted(proved["decisions"]), ["tests/test_ab.py"])
        self.assertEqual(proved["reusable_by_proof"], 1)

    def test_runtime_data_directory_is_not_an_input(self):
        appender = """import os
os.makedirs("data", exist_ok=True)
if os.path.exists("data/log.jsonl"):
    open("data/log.jsonl").read()
open("data/log.jsonl", "a").write("{name}\\n")
open(os.environ["LIT_TEST_MARKER"], "a").write("{name}\\n")
assert "ok" in open("src/{name}.py").read()
"""
        self.commit({".gitignore": "data/\n", "tests/test_a.py": appender.format(name="a"),
                     "tests/test_b.py": appender.format(name="b")})
        (self.work / "data").mkdir()
        (self.work / "data" / "log.jsonl").write_text("left by an earlier run\n")
        self.run_units()
        again, _ = self.run_units()
        # Without scratch the log is read and then rewritten, so no file ever gets a footprint.
        self.assertEqual(again["predicted_reusable"], 0)
        self.run_units(scratch=["data"])
        reused, ran = self.run_units(scratch=["data"], mode="enforce")
        self.assertEqual((reused["predicted_reusable"], ran), (2, []))
        self.commit({"src/a.py": "ok, changed\n"})
        changed, ran = self.run_units(scratch=["data"], mode="enforce")
        self.assertEqual(ran, ["a"])
        # A file the commit tracks under scratch is still an input.
        self.run_units(scratch=["data", "src"])
        self.commit({"src/b.py": "ok, changed too\n"})
        tracked, ran = self.run_units(scratch=["data", "src"], mode="enforce")
        self.assertEqual(ran, ["b"])
        # A store recorded with scratch is not reused by a run without it.
        plain, _ = self.run_units(mode="plan")
        self.assertEqual(plain["first_reasons"].get("scratch"), 2)

    def test_scratch_must_be_a_plain_repository_path(self):
        with self.assertRaises(ValueError):
            self.run_units(scratch=["../x"])

    def test_plan_runs_nothing_and_lists_skippable_files(self):
        self.run_units()
        self.commit({"src/b.py": "ok again\n"})
        plan, ran = self.run_units(mode="plan")
        self.assertEqual(ran, [])
        self.assertEqual(plan["reusable"], ["tests/test_a.py"])
        self.assertEqual(sorted(plan["decisions"]), ["tests/test_b.py"])

    def test_a_plan_reads_a_file_that_many_records_name_only_once(self):
        from concurrent_merge import footprint
        self.run_units()
        read, digest = [], footprint.file_digest
        with patch.object(footprint, "file_digest", lambda path: read.append(str(path)) or digest(path)):
            plan, _ = self.run_units(mode="plan")
        self.assertEqual(len(plan["reusable"]), 2)
        # Both tests ran the same Python, so their records name the same files outside the checkout.
        outside = [path for path in read if not path.startswith(str(self.work))]
        self.assertTrue(outside)
        self.assertEqual(len(outside), len(set(outside)))


class BunLogTests(unittest.TestCase):
    def test_failed_files_are_the_ones_bun_names(self):
        from concurrent_merge.bun_log import failed_files, score

        log = "bun test v1.4.4\nsrc/two.test.ts:\nerror: expect(received).toBe(expected)\n" \
              "(fail) y [0.15ms]\nsrc/three.test.tsx:\n# Unhandled error between tests\n" \
              " 2 pass\n 1 fail\nRan 3 tests across 3 files. [5.00ms]\n"
        self.assertEqual(failed_files(log), {"src/two.test.ts", "src/three.test.tsx"})
        with tempfile.NamedTemporaryFile("w", suffix=".log", delete=False) as f:
            f.write(log)
        self.addCleanup(os.unlink, f.name)
        plan = dict(commit="c", units=3, reusable=["src/one.test.ts", "src/two.test.ts"],
                    seconds_predicted_reusable=1.0, first_reasons={})
        self.assertEqual(score(plan, [f.name])["unsound"], ["src/two.test.ts"])

    def test_under_github_actions_only_files_with_a_failure_in_their_group_failed(self):
        from concurrent_merge.bun_log import failed_files

        log = "::group::src/one.test.ts:\n(pass) x [1ms]\n::endgroup::\n(fail) stray [1ms]\n" \
              "::group::src/two.test.ts:\n(fail) y [1ms]\n::endgroup::\n\nRan 2 tests across 2 files. [5.00ms]\n"
        self.assertEqual(failed_files(log), {"src/two.test.ts"})


class BunBatchTests(unittest.TestCase):
    units = ["a.test.ts", "b.test.ts"]
    failure = "a.test.ts:\n(fail) first\n"
    summary = "Ran 9 tests across 2 files. [1.00ms]\n"

    def test_retry_needs_one_final_summary_for_the_dispatched_files(self):
        for tail in ("", "Ran 1 test across 1 file.\n", "Ran 3 tests across 3 files.\n",
                     self.summary * 2, self.summary + "aborted\n", "Ran 1 test across 2 files",
                     "Ran 1 test across " + "9" * 5000 + " files.\n"):
            with self.subTest(tail=tail[:60]):
                self.assertIsNone(batch_failures("bun", self.failure + tail, self.units))
        output = (self.failure + self.summary).replace("\n", "\r\n") + "\r\n"
        self.assertEqual(batch_failures("bun", output, self.units), {"a.test.ts"})
        self.assertIsNone(batch_failures(None, output, self.units))
        self.assertEqual(batch_failures("bun", self.failure + "Ran 1 test across 1 file.", self.units[:1]),
                         {"a.test.ts"})

    def test_every_requested_name_must_survive_the_header_parser(self):
        for other in ("dir with spaces/b.test.ts", "b:test.ts", "./b.test.ts", "other.py", "b\udcff.ts"):
            with self.subTest(other=other):
                text = self.failure + other + ":\n(fail) second\n" + self.summary
                self.assertIsNone(batch_failures("bun", text, ["a.test.ts", other]))
        self.assertEqual(batch_failures("bun", self.failure + self.summary, ["a.test.ts", "ui/Ã©.test.mjs"]),
                         {"a.test.ts"})

    def test_github_report_requires_a_complete_group_for_each_dispatched_file(self):
        first = "::group::a.test.ts:\n(pass) a\n::endgroup::\n"
        second = "::group::./b.test.ts:\n(pass) b\n::endgroup::\n"
        totals = " 7 pass\n 1 skip\n 1 todo\n 0 fail\n 12 expect() calls\n" + self.summary
        full = first + second + totals
        # The runner sorts its arguments after assigning files to the worker.
        for text in (full, full.replace("\n", "\r\n")):
            self.assertIsNone(batch_failures("bun-github", text, self.units[::-1], passed=True))
        for text in ("", "::group::a.test.ts:\n", first + totals, first * 2 + totals,
                     second + first + totals, full.replace("b.test", "c.test"),
                     full.replace("::endgroup::", "", 1), "::endgroup::\n" + full,
                     full.replace("0 fail", "1 fail"), full.replace("0 fail", ""),
                     full.replace("7 pass", "6 pass"), full.replace("7 pass", "9" * 100 + " pass"),
                     full.replace("(pass)", "(fail)"), full.replace("2 files", "1 file"),
                     full + "tail\n", full + self.summary, first + second,
                     " 7 pass\n" + full.replace(" 7 pass\n", ""), full.replace("1 todo", "1 skip")):
            with self.subTest(text=text), self.assertRaisesRegex(ValueError, "Bun"):
                batch_failures("bun-github", text, self.units, passed=True)
        self.assertIsNone(batch_failures("bun", "", self.units, passed=True))

    def test_github_report_does_not_narrow_a_retry_after_a_missing_group(self):
        first = "::group::a.test.ts:\n(fail) first\n::endgroup::\n"
        second = "::group::b.test.ts:\n(pass) other\n::endgroup::\n"
        self.assertIsNone(batch_failures("bun-github", first + self.summary, self.units))
        self.assertEqual(batch_failures("bun-github", first + second + self.summary, self.units),
                         {"a.test.ts"})

    def test_success_cannot_contradict_the_dispatch(self):
        for text in ("Ran 3 tests across 1 file.\n", self.summary * 2):
            with self.assertRaisesRegex(ValueError, "Bun batch summary"):
                batch_failures("bun", text, self.units, passed=True)
        for text in ("", self.summary):
            self.assertIsNone(batch_failures("bun", text, self.units, passed=True))


class SlowestUnitsTests(unittest.TestCase):
    def store(self, seconds):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        directory = Path(tmp.name) / "job"
        (directory / "units").mkdir(parents=True)
        for name, s in seconds.items():
            unit_path(directory, name).write_text(json.dumps(
                dict(kind="lit-unit-footprints", units={name: dict(seconds=s)})), encoding="utf8")
        (directory / "units" / "torn.json").write_text("{", encoding="utf8")
        return directory

    def test_ranks_by_recorded_seconds_with_each_share(self):
        report = slowest(self.store({"a": 1, "b": 30, "c": 9, "d": None}), top=2)
        self.assertEqual([(u["unit"], u["seconds"], u["percent"]) for u in report["slowest"]],
                         [("b", 30.0, 75.0), ("c", 9.0, 22.5)])
        self.assertEqual((report["units"], report["seconds"]), (4, 40.0))
        self.assertEqual([(g["units"], g["seconds"]) for g in report["spread"]],
                         [(2, 1.0), (1, 9.0), (1, 30.0), (0, 0.0)])

    def test_one_long_unit_is_the_floor_however_many_shards(self):
        directory = self.store({"long": 240, **{f"s{i}": 1 for i in range(60)}})
        self.assertEqual(slowest(directory, shards=1)["floor_seconds"], 300.0)
        self.assertEqual(slowest(directory, shards=3)["floor_seconds"], 240.0)

    def test_an_empty_store_reports_nothing_to_rank(self):
        report = slowest(self.store({}), shards=2)
        self.assertEqual((report["units"], report["slowest"], report["floor_seconds"]), (0, [], 0.0))


class ShardTests(unittest.TestCase):
    def test_shared_shard_plan_uses_initial_weights_and_covers_later_misses(self):
        from concurrent_merge.shards import claim
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "suite"
            names = dict(a=60, b=30, c=30, d=1, e=1, f=500)
            decisions = {n: dict(prior_seconds=w) for n, w in names.items()}
            first, plan, reused = claim(directory, "head", "enforce", decisions, "abcde", 0, 2, [])
            self.assertEqual(first, ["a", "d"])
            self.assertEqual(reused, 1)
            # The other worker sees different durations and two new hits.
            changed = {n: {} for n in reversed(names)}
            second, same, reused = claim(directory, "head", "enforce", changed, "bce", 1, 2, [])
            self.assertEqual(second, ["b", "c", "e"])
            self.assertEqual(same, plan)
            self.assertEqual(reused, 0)
            # f was initially reusable. No assignment can excuse it from running.
            self.assertEqual(claim(directory, "head", "enforce", changed, "f", 0, 2, []), (["f"], plan, 2))
            for commit, mode, count, pins, universe in (
                ("new", "enforce", 2, [], changed), ("head", "shadow", 2, [], changed),
                ("head", "enforce", 3, [], changed), ("head", "enforce", 2, ["b"], changed),
                ("head", "enforce", 2, [], dict(changed, g={})),
            ):
                _, other, _ = claim(directory, commit, mode, universe, universe, 0, count, pins)
                self.assertNotEqual(other, plan)

    def test_shard_plan_rejects_damage_and_invalid_owners_even_with_matching_digest(self):
        from concurrent_merge.shards import claim, _digest
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "suite"
            args = directory, "head", "shadow", {"a": {}, "b": {}}, "ab", 0, 2, ["a"]
            claim(*args)
            path, = (directory / "shards").glob("*.json")
            for owners in ([], [0, 1, 0], [0, 2], [0, -1], [0, False], [1, 0]):
                text = json.dumps(dict(owners=owners, digest=_digest([path.stem, owners])))
                path.write_text(text)
                with self.assertRaisesRegex(ValueError, "Invalid shard plan"):
                    claim(*args)
                self.assertEqual(path.read_text(), text)

    def test_shard_workers_with_competing_weights_use_one_complete_plan(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Barrier
        from concurrent_merge.shards import claim
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp) / "suite"
            names = list("abcdefghijkl")
            ready = Barrier(4)

            def worker(i):
                decisions = {n: dict(prior_seconds=100 if j == i else 1) for j, n in enumerate(names)}
                ready.wait(timeout=10)
                return claim(directory, "head", "enforce", decisions, names, i, 4, ["k"])

            with ThreadPoolExecutor(max_workers=4) as pool:
                results = list(pool.map(worker, range(4)))
            self.assertEqual(len({plan for _, plan, _ in results}), 1)
            self.assertIn("k", results[0][0])
            self.assertEqual(sorted(n for group, _, _ in results for n in group), names)
            self.assertEqual(len(list((directory / "shards").iterdir())), 1)

    def test_shards_cover_every_name_once_and_balance_seconds(self):
        from concurrent_merge.unit_store import shard_of

        weights = {"a": 60, "b": 30, "c": 30, "d": 1, "e": 1}
        parts = [shard_of(weights, weights, i, 2) for i in range(2)]
        self.assertEqual(sorted(parts[0] + parts[1]), sorted(weights))
        self.assertEqual(parts[0], ["a", "d"])
        self.assertEqual(parts[1], ["b", "c", "e"])

    def test_pinned_names_all_go_to_shard_zero(self):
        from concurrent_merge.unit_store import shard_of

        weights = {"a": 60, "b": 30, "c": 30, "d": 1, "e": 1}
        parts = [shard_of(weights, weights, i, 2, pinned=["d", "e"]) for i in range(2)]
        self.assertEqual(sorted(parts[0] + parts[1]), sorted(weights))
        self.assertTrue({"d", "e"} <= set(parts[0]))


if __name__ == "__main__":
    unittest.main()
