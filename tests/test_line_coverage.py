"""A callable can return before its first interior line runs."""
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
    def test_shared_boundaries_and_missing_lines_stay_dependencies(self):
        spans = {"outer": (1, 8), "outer/return": (2, 4), "outer/throw": (4, 6),
                 "absent": (10, 12), "cold": (14, 16)}
        table = {"symbols": {n: dict(start=a, end=b) for n, (a, b) in spans.items()}}
        hits = {1: 0, 3: 0, 4: 1, 5: 0, 7: 0, 15: 0}
        self.assertEqual(line_coverage.dependencies(table, hits),
                         ["", "absent", "outer", "outer/return", "outer/throw"])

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

    def test_quorum_cannot_upgrade_an_older_observation(self):
        def read(version):
            unit = {"symbols": {"lib.ts": [""]}}
            if version:
                unit["symbol_coverage"] = version
            return proof._coverage({"units": {"test": unit}, "tracked": {"lib.ts": ["100644", "1"]}},
                                   "test", {"1": {"": "digest"}})

        new = line_coverage.FORMAT
        for a, b in ((new, None), (None, new), (new, "unknown")):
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
            template = ["bun", "test", "{lcov}", "./{}"]

            def run(mode, code=0):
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

            self.assertEqual(run("shadow")["ran"], 1)
            source.write_text(original.replace("return 5", "return 6"))
            git("commit", "-qam", "unobserved function")
            self.assertEqual(run("plan")["reusable"], [name])
            record = proof.unit_path(store / "test", name)
            saved = record.read_bytes()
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
