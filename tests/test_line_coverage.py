"""A callable can return before its first interior line runs."""
from functools import partial
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from concurrent_merge import line_coverage, proof
from concurrent_merge.unit_store import cached_units


class BoundaryTests(unittest.TestCase):
    def run_unit(self, repo, store, name, mode, code=0):
        root = repo.parent
        template = ["bun", "test", "{lcov}", "./{}"]
        if not os.environ.get("LIT_BIN"):
            result = cached_units(repo, "test", store, template, names=[name], allow_network=True,
                                  mode=mode, symbols=["*.ts"], audit_rate=0, log=str(root / "run.log"))
            self.assertEqual(result["exit_code"], code)
            return result
        receipt = root / "result.json"
        done = subprocess.run(
            [os.environ["LIT_BIN"], "cached-units", "--store", str(store), "--job", "test",
             "--each", " ".join(template), "--discover", "*.test.ts", "--mode", mode,
             "--symbols", "*.ts", "--allow-network", "--audit-rate", "0",
             "--receipt", str(receipt), "--log", str(root / "run.log")],
            cwd=repo, capture_output=True, text=True)
        self.assertEqual(done.returncode, code, done.stdout + done.stderr)
        return json.loads(receipt.read_text())

    @unittest.skipUnless(shutil.which("strace") and shutil.which("bun"), "needs strace and Bun")
    def test_coverage_cannot_explain_a_second_use_of_the_source(self):
        if int(Path("/proc/self/status").read_text().split("TracerPid:")[1].split()[0]):
            self.skipTest("needs no outer tracer")
        source = ("export function used() {\n  return 1\n}\n"
                  "export function other() {\n  return 2\n}\n")
        checks = {
            "child": 'expect(Bun.spawnSync([process.execPath, "child.ts"]).exitCode).toBe(0)',
            "bytes": 'expect(readFileSync("lib.ts", "utf8")).toContain("return 2\\n")',
            "size": f'expect(statSync("lib.ts").size).toBe({len(source)})',
            "control": 'expect(Bun.spawnSync([process.execPath, "-e", "0"]).exitCode).toBe(0)',
        }
        for case, check in checks.items():
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                repo = root / "repo"
                repo.mkdir()

                def git(*args):
                    subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@localhost", *args],
                                   cwd=repo, capture_output=True, check=True)

                git("init", "-q", "-b", "main")
                name = "read.test.ts"
                (repo / "lib.ts").write_text(source)
                (repo / "child.ts").write_text(
                    'import {other} from "./lib"\nprocess.exit(other() === 2 ? 0 : 1)\n')
                (repo / name).write_text(
                    'import {expect, test} from "bun:test"\nimport {used} from "./lib"\n'
                    'import {readFileSync, statSync} from "node:fs"\n'
                    'test("read", () => {\n  expect(used()).toBe(1)\n  ' + check + '\n})\n')
                git("add", ".")
                git("commit", "-qm", "one module")
                run = partial(self.run_unit, repo, root / "store", name)
                self.assertEqual(run("shadow")["ran"], 1)
                self.assertEqual(run("enforce")["reused"], 1)
                (repo / "lib.ts").write_text(source.replace("return 2", "return 20"))
                git("commit", "-qam", "change only the function absent from parent coverage")
                if case == "control":
                    self.assertEqual(run("plan")["reusable_by_function"], 1)
                    self.assertEqual(run("enforce")["reused"], 1)
                else:
                    self.assertEqual(run("plan")["reusable"], [])
                    self.assertEqual(run("enforce", code=1)["failed"], [name])

    def test_shared_boundaries_and_missing_lines_stay_dependencies(self):
        spans = {"outer": (1, 8), "outer/return": (2, 4), "outer/throw": (4, 6),
                 "absent": (10, 12), "cold": (14, 16)}
        table = {"symbols": {n: dict(start=a, end=b) for n, (a, b) in spans.items()}}
        hits = {1: 0, 3: 0, 4: 1, 5: 0, 7: 0, 15: 0}
        self.assertEqual(line_coverage.dependencies(table, hits),
                         ["", "absent", "outer", "outer/return", "outer/throw"])

    @unittest.skipUnless(shutil.which("strace") and shutil.which("bun"), "needs strace and Bun")
    def test_unchanged_call_can_resolve_to_a_new_function(self):
        if int(Path("/proc/self/status").read_text().split("TracerPid:")[1].split()[0]):
            self.skipTest("needs no outer tracer")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()

            def git(*args):
                subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@localhost", *args],
                               cwd=repo, capture_output=True, check=True)

            git("init", "-q", "-b", "main")
            source = repo / "lib.ts"
            original = ("function rate(n: number) {\n  return n + 1\n}\n"
                        "export function total() {\n  return rate(8)\n}\n"
                        "export function cold() {\n  return 0\n}\n")
            source.write_text(original)
            name = "check.test.ts"
            (repo / name).write_text(
                'import {test, expect} from "bun:test"\nimport * as api from "./lib"\n'
                'test("total", () => expect(api.total()).toBe(9))\n'
                'test("names", () => expect(Object.keys(api).sort()).toEqual(["cold", "total"]))\n')
            git("add", ".")
            git("commit", "-qm", "original")
            store = root / "store"
            run = partial(self.run_unit, repo, store, name)

            self.assertEqual(run("shadow")["failed"], [])
            cases = {
                "added": original + "export function extra() {\n  return 2\n}\n",
                "removed": original[:original.index("export function cold")],
                "hidden": original.replace("export function cold", "function cold"),
                "captured": original.replace("  return rate(8)",
                                             "  function rate(n: number) {\n    return n + 2\n  }\n  return rate(8)"),
            }
            for label, text in cases.items():
                with self.subTest(label=label):
                    source.write_text(text)
                    git("commit", "-qam", label)
                    self.assertEqual(run("plan")["reusable"], [])
            self.assertEqual(run("enforce", code=1)["failed"], [name])

    def test_lcov_aliases_accumulate_and_partial_input_defers_to_whole_file(self):
        def read(text):
            return line_coverage.read(text, "web", "/repo/")

        first = "SF:../lib.ts\nDA:1,1,checksum\nend_of_record\n"
        other = "SF:/repo/lib.ts\nDA:1,0\nDA:2,1\nend_of_record\n"
        for report in (first + other, other + first):
            self.assertEqual(read(report), {"lib.ts": {1: True, 2: True}})
        for bad in ("SF:../lib.ts\nDA:2,0\n", "DA:1,1\n", "SF:lib.ts\nSF:other.ts\nend_of_record\n",
                    "SF:lib.ts\nDA:1,-1\nend_of_record\n", "SF:lib.ts\nDA:0,0\nend_of_record\n",
                    "SF:lib.ts\nDA:1,9223372036854775808\nend_of_record\n"):
            with self.subTest(bad=bad):
                self.assertEqual(read(first + bad), {})

    def test_binding_digest_matches_rust_for_unicode_and_nested_names(self):
        table = dict(symbols={"": {}, "cost": {}, "a/b": {}, "café": {}},
                     exports=["cost", "café"], star=False)
        expected = "3d1bc00bc6e80060c32db52fdfdfc11d04387b9d256f2e4e3758dd097f73d11b"
        self.assertEqual(line_coverage.binding_digest(table), expected)
        self.assertEqual(line_coverage.binding_digest(dict(table, exports=["café", "cost"])), expected)
        self.assertNotEqual(line_coverage.binding_digest(dict(table, exports=["cost"])), expected)
        self.assertIsNone(line_coverage.with_bindings(dict(table, star=True)))

    def test_quorum_cannot_upgrade_an_older_observation(self):
        def read(version):
            unit = {"symbols": {"lib.ts": [""]}}
            if version:
                unit["symbol_coverage"] = version
            return proof._coverage({"units": {"test": unit}, "tracked": {"lib.ts": ["100644", "1"]}},
                                   "test", {"1": {"": "digest"}})

        new = line_coverage.FORMAT
        for a, b in ((new, None), (None, new), (new, "unknown"), (new, "inclusive-v1"),
                     (new, "bindings-v2")):
            kept = read(a)
            self.assertIn("lib.ts", kept)
            proof._combine_coverage(kept, read(b))
            self.assertEqual(kept, {})

    @unittest.skipUnless(shutil.which("strace") and shutil.which("bun"), "needs strace and Bun")
    def test_return_on_declaration_line_is_a_dependency(self):
        if int(Path("/proc/self/status").read_text().split("TracerPid:")[1].split()[0]):
            self.skipTest("needs no outer tracer")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()

            def git(*args):
                subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@localhost", *args],
                               cwd=repo, capture_output=True, check=True)

            git("init", "-q", "-b", "main")
            source = repo / "lib.ts"
            original = ("export function check(ok: boolean) { if (ok) return 1\n"
                        "  return 0\n}\nexport function other() {\n  return 5\n}\n")
            source.write_text(original)
            name = "check.test.ts"
            (repo / name).write_text(
                'import {test, expect} from "bun:test"\nimport {check} from "./lib"\n'
                'test("check", () => expect(check(true)).toBe(1))\n')
            git("add", ".")
            git("commit", "-qm", "original")
            store = root / "store"
            run = partial(self.run_unit, repo, store, name)

            self.assertEqual(run("shadow")["ran"], 1)
            source.write_text(original.replace("return 5", "return 6"))
            git("commit", "-qam", "unobserved function")
            self.assertEqual(run("plan")["reusable"], [name])
            record = proof.unit_path(store / "test", name)
            saved = record.read_bytes()
            # A new blob table alone cannot promote a legacy observation.
            for mode in ("old-collector", "bindings-v2", "missing-binding"):
                older = json.loads(saved)
                unit = older["units"][name]
                if mode == "old-collector":
                    unit["symbol_coverage"] = "inclusive-v1"
                elif mode == "bindings-v2":
                    unit["symbol_coverage"] = mode
                else:
                    unit["symbols"]["lib.ts"].remove(line_coverage.BINDINGS)
                record.write_text(json.dumps(older))
                self.assertEqual(run("plan")["reusable"], [], mode)
            record.write_bytes(saved)
            source.write_text(original.replace("return 1", "return 7"))
            git("commit", "-qam", "observed opening line")
            self.assertEqual(run("plan")["reusable"], [])
            self.assertEqual(run("enforce", code=1)["failed"], [name])
            # A legacy writer omitted check. Even a shared blob table from the
            # newer writer cannot upgrade that unit's coverage.
            legacy = json.loads(saved)
            unit = legacy["units"][name]
            unit.pop("symbol_coverage")
            unit["symbols"]["lib.ts"] = [""]
            record.write_text(json.dumps(legacy))
            self.assertEqual(run("plan")["reusable"], [])
            source.write_text(original)
            git("commit", "-qam", "unchanged tracked bytes")
            self.assertEqual(run("plan")["reusable"], [name])
