from datetime import datetime, timedelta, timezone
import gzip
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from concurrent_merge import proof
from concurrent_merge.unit_store import cached_units
from tests.test_unit_store import TEST, traced

COMMIT, TREE = "a" * 40, "b" * 40
IMAGE = "debian@sha256:" + "c" * 64


def record(commit=COMMIT, name="tests/test_a.py", exit_code=0, read=None, seconds=1.0):
    tracked = {"src/a.py": read} if read else {}
    return dict(kind="lit-unit-footprints", commit=commit, tracked=tracked, external={},
                units={name: dict(exit_code=exit_code, incomplete=[], seconds=seconds,
                                  tracked=sorted(tracked))})


class ProofIndexTests(unittest.TestCase):
    def test_recovery_requires_the_current_local_counter(self):
        from concurrent_merge.proof_index import Index, invalidate, unit_path

        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder) / "job"
            index = Index(directory)
            original, recovery = unit_path(directory, "a"), unit_path(directory, "a", 1)
            self.assertTrue(index.allows("a", original))
            self.assertFalse(index.allows("a", recovery))
            invalidate(directory, "a")
            self.assertFalse(index.allows("a", original))
            self.assertTrue(index.allows("a", recovery))
            invalidate(directory, "a")
            self.assertFalse(index.allows("a", recovery))
            (directory / "invalidations" / "units" / original.stem).write_bytes(b"")
            self.assertFalse(index.allows("a", original))
            self.assertFalse(index.allows("a", recovery))
            self.assertTrue(index.allows("b", unit_path(directory, "b")))


class AuditBatchTests(unittest.TestCase):
    def test_concurrent_workers_preserve_every_observation(self):
        from concurrent.futures import ThreadPoolExecutor

        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "nested" / "book.json"
            snapshots = [proof.Book.load(path) for _ in range(24)]

            def finish(i):
                snapshots[i].commit_audits(path, {
                    "always": dict(ok=1, wrong=0),
                    "sometimes": dict(ok=int(i % 2 == 0), wrong=i % 2),
                })

            with ThreadPoolExecutor(max_workers=8) as pool:
                list(pool.map(finish, range(len(snapshots))))
            book = proof.Book.load(path)
            self.assertEqual(book.data["always"]["clean"], 24)
            self.assertEqual(book.data["sometimes"]["clean"], 0)
            self.assertEqual(book.data["sometimes"]["failed"], 12)
            self.assertIsNotNone(book.dropped_before("sometimes"))

    def test_only_observations_after_a_reset_can_earn_credit(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "book.json"
            stale = proof.Book()
            stale.commit_audits(path, {"bench": dict(ok=0, wrong=1)})
            fresh = proof.Book.load(path)
            fresh.commit_audits(path, {"bench": dict(ok=3, wrong=0)})
            stale.commit_audits(path, {"bench": dict(ok=20, wrong=0), "other": dict(ok=1, wrong=0)})
            saved = proof.Book.load(path)
            self.assertEqual(saved.data["bench"]["clean"], 3)
            self.assertEqual(saved.data["other"]["clean"], 1)
            self.assertEqual(saved.dropped_before("bench"), fresh.dropped_before("bench"))
            saved.record("bench", False, now=fresh.dropped_before("bench") - timedelta(days=1))
            self.assertEqual(saved.dropped_before("bench"), fresh.dropped_before("bench"))

    def test_worker_does_not_overwrite_damaged_or_replaced_book(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "book.json"
            planned = proof.Book()
            planned.record("bench", False)
            for replacement in ("", "[]", "{}", '{"kind":"lit-audit-book","signers":[]}',
                                '{"kind":"lit-audit-book","signers":{}}',
                                '{"kind":"lit-audit-book","parent":"new","signers":{"bench":{}}}'):
                with self.subTest(replacement=replacement):
                    path.write_text(replacement)
                    with self.assertRaises(ValueError):
                        planned.commit_audits(path, {"bench": dict(ok=1, wrong=0)})
                    self.assertEqual(path.read_text(), replacement)

    def test_only_later_clean_batches_rebuild_the_streak(self):
        book = proof.Book()
        now = datetime.now(timezone.utc)
        book.record_batch("bench", ok=40, wrong=0)
        self.assertEqual(book.share("bench"), 0.25)
        book.record_batch("bench", ok=40, wrong=2, now=now)
        self.assertEqual(book.share("bench"), 1)
        self.assertEqual(book.data["bench"]["failed"], 2)
        self.assertEqual(book.dropped_before("bench"), now)
        book.record_batch("bench", ok=19, wrong=0)
        self.assertEqual(book.share("bench"), 1)
        book.record("bench", True)
        self.assertEqual(book.share("bench"), 0.5)
        self.assertEqual(book.dropped_before("bench"), now)


@unittest.skipUnless(shutil.which("ssh-keygen"), "needs ssh-keygen")
class ProofTests(unittest.TestCase):
    """Keys here are throwaway test keys made in a temporary folder."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.keys = {name: self.key(name) for name in ("bench", "laptop")}
        self.allowed = self.root / "allowed_signers"
        self.allowed.write_text(f"bench@lit namespaces=\"lit-proof\" {self.keys['bench'].with_suffix('.pub').read_text()}")

    def key(self, name):
        path = self.root / name
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", name, "-f", str(path)], check=True)
        return path

    def packed(self, store=None, **kw):
        store = store or self.root / "store"
        unit = store / "unit" / "units"
        unit.mkdir(parents=True, exist_ok=True)
        (unit / "a.json").write_text(json.dumps(record()))
        (unit / "old.json").write_text(json.dumps(record(commit="d" * 40, name="tests/test_old.py")))
        (unit / "failed.json").write_text(json.dumps(record(name="tests/test_f.py", exit_code=1)))
        out = proof.pack(store, ["unit"], repository="o/r", commit=COMMIT, tree=TREE, image=IMAGE,
                         out=self.root / "p" / "proof.json.gz", **kw)
        return out, proof.sign(out, self.keys["bench"])

    def check(self, path, sig, **kw):
        options = dict(repository="o/r", commits=[COMMIT], image=IMAGE)
        options.update(kw)
        return proof.verify(path, sig, self.allowed, **options)

    def test_a_signed_proof_carries_only_this_commits_passing_records(self):
        path, sig = self.packed()
        payload = self.check(path, sig)
        self.assertEqual(payload["signer"], "bench@lit")
        self.assertTrue(payload["fingerprint"].startswith("SHA256:"))
        self.assertEqual(list(payload["jobs"]["unit"]["units"]), ["tests/test_a.py"])
        store = self.root / "taken"
        self.assertEqual(proof.unpack(payload, store), 1)
        self.assertEqual(len(list((store / "unit" / "units").glob("*.json"))), 1)

    def test_every_mismatch_is_rejected(self):
        path, sig = self.packed()
        now = datetime.now(timezone.utc)
        cases = {
            "other repository": dict(repository="o/other"),
            "other commit": dict(commits=["e" * 40]),
            "other image": dict(image="debian@sha256:" + "f" * 64),
            "too old": dict(now=now + timedelta(hours=73)),
            "revoked key": dict(revoked=[self.check(path, sig)["fingerprint"]]),
        }
        for label, kw in cases.items():
            with self.subTest(label), self.assertRaises(proof.Rejected):
                self.check(path, sig, **kw)

    def test_a_key_not_listed_or_changed_contents_are_rejected(self):
        path, _ = self.packed()
        laptop = proof.sign(path, self.keys["laptop"])
        with self.assertRaisesRegex(proof.Rejected, "allowed signer"):
            self.check(path, laptop)
        path, sig = self.packed()
        payload = json.loads(gzip.decompress(path.read_bytes()))
        payload["jobs"]["unit"]["units"]["tests/test_b.py"] = record(name="tests/test_b.py")
        path.write_bytes(gzip.compress(json.dumps(payload).encode()))
        with self.assertRaisesRegex(proof.Rejected, "does not match"):
            self.check(path, sig)

    def test_a_failing_record_smuggled_into_a_signed_proof_is_rejected(self):
        store = self.root / "store"
        path, _ = self.packed(store)
        payload = json.loads(gzip.decompress(path.read_bytes()))
        payload["jobs"]["unit"]["units"]["tests/test_f.py"] = record(name="tests/test_f.py", exit_code=1)
        path.write_bytes(gzip.compress(json.dumps(payload).encode()))
        sig = proof.sign(path, self.keys["bench"])
        with self.assertRaisesRegex(proof.Rejected, "not a passing record"):
            self.check(path, sig)

    def test_signed_function_table_collection_must_be_a_mapping(self):
        path, _ = self.packed()
        payload = json.loads(gzip.decompress(path.read_bytes()))
        payload["jobs"]["unit"]["symbols"] = []
        path.write_bytes(gzip.compress(json.dumps(payload).encode()))
        with self.assertRaisesRegex(proof.Rejected, "Expected a JSON object"):
            self.check(path, proof.sign(path, self.keys["bench"]))

    def test_signed_directory_digests_require_matching_child_names(self):
        from concurrent_merge.footprint import listing_digest
        path, _ = self.packed()
        payload = json.loads(gzip.decompress(path.read_bytes()))
        name = "tests/test_a.py"
        bundle = payload["jobs"]["unit"]["units"][name]
        names = ["café", "helper.py"]
        bundle["units"][name]["listings"] = {"src": listing_digest(names)}
        for children in [None, {}, {"src": []}, {"src": "text"}, {"src": [None]}, {"src": names[::-1]}]:
            with self.subTest(children=children):
                bundle["listing_children"] = children
                path.write_bytes(gzip.compress(json.dumps(payload).encode()))
                with self.assertRaisesRegex(proof.Rejected, "Invalid directory listing"):
                    self.check(path, proof.sign(path, self.keys["bench"]))
        bundle["listing_children"] = {"src": names}
        path.write_bytes(gzip.compress(json.dumps(payload).encode()))
        self.check(path, proof.sign(path, self.keys["bench"]))

    def test_listing_kinds_must_align_and_agree_before_combining_votes(self):
        from concurrent_merge.footprint import listing_digest
        name = "tests/test_a.py"
        bundle = record(name=name)
        unit = bundle["units"][name]
        names = ["a", "b"]
        bundle["listing_children"] = {"src": names}
        unit["listings"] = {"src": listing_digest(names)}
        legacy = proof.agreement_key(bundle, name)
        for invalid in (None, {}, {"src": "d"}, {"src": "xx"}, {"other": "fd"}):
            unit["listing_kinds"] = invalid
            self.assertFalse(proof._valid_listings(bundle, unit), invalid)
        votes = {legacy}
        for kinds in ("fd", "df", "fl"):
            unit["listing_kinds"] = {"src": kinds}
            self.assertTrue(proof._valid_listings(bundle, unit))
            votes.add(proof.agreement_key(bundle, name))
        self.assertEqual(len(votes), 4)

    def test_signers_come_from_the_target_branch_not_the_change(self):
        repo = self.root / "repo"
        run = lambda *a: subprocess.run(["git", "-C", str(repo), "-c", "user.name=T", "-c", "user.email=t@l", *a],
                                        check=True, capture_output=True)
        subprocess.run(["git", "init", "-q", "-b", "main", str(repo)], check=True)
        (repo / ".lit").mkdir()
        (repo / ".lit" / "allowed_signers").write_text(self.allowed.read_text())
        run("add", "-A"); run("commit", "-qm", "signers")
        run("checkout", "-qb", "pr")
        (repo / ".lit" / "allowed_signers").write_text(
            f"laptop@lit {self.keys['laptop'].with_suffix('.pub').read_text()}")
        run("commit", "-qam", "add my own key")
        path, _ = self.packed()
        laptop = proof.sign(path, self.keys["laptop"])
        allowed = proof.signers_at(repo, "main", self.root / "from-main")
        with self.assertRaises(proof.Rejected):
            proof.verify(path, laptop, allowed, repository="o/r", commits=[COMMIT])


@unittest.skipUnless(shutil.which("ssh-keygen") and shutil.which("strace") and not traced(),
                     "needs ssh-keygen, strace and no outer tracer")
class ProofRoundTripTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.work, self.store, self.marker = self.root / "work", self.root / "store", self.root / "marker"
        self.git("init", "-q", "-b", "main", str(self.work), cwd=self.root)
        files = {"README.md": "x\n"}
        for name in ("a", "b"):
            files[f"src/{name}.py"] = "ok\n"
            files[f"tests/test_{name}.py"] = TEST.format(name=name)
        files["tests/test_ab.py"] = """import os, sys
open(os.environ["LIT_TEST_MARKER"], "a").write("ab\\n")
sys.exit(0 if all("ok" in open(f"src/{n}.py").read() for n in "ab") else 1)
"""
        self.commit(files)
        env = patch.dict(os.environ, {"LIT_TEST_MARKER": str(self.marker)})
        env.start()
        self.addCleanup(env.stop)

    def git(self, *args, cwd=None):
        return subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@localhost", *args],
                              cwd=cwd or self.work, check=True, capture_output=True).stdout.decode().strip()

    def commit(self, files):
        for path, text in files.items():
            (self.work / path).parent.mkdir(parents=True, exist_ok=True)
            (self.work / path).write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "change")

    def units(self, store, **kw):
        self.marker.write_text("")
        result = cached_units(self.work, "unit", store, [sys.executable, "{}"],
                              discover=["tests/test_*.py"], log=os.devnull, **kw)
        return result, sorted(self.marker.read_text().split())

    def test_a_proof_pushed_from_one_machine_lets_the_merge_skip_what_it_covers(self):
        self.units(self.store)                               # main's records at the base
        bench = self.root / "bench-store"
        shutil.copytree(self.store, bench)
        self.git("checkout", "-q", "-b", "pr")
        self.commit({"src/a.py": "ok from the pr\n"})
        pr_head = self.git("rev-parse", "HEAD")
        self.units(bench, mode="enforce")                    # the signing machine runs the PR
        key = self.root / "bench"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key)], check=True)
        allowed = self.root / "allowed"
        allowed.write_text("bench@lit " + key.with_suffix(".pub").read_text())
        packed = proof.pack(bench, ["unit"], repository="o/r", commit=pr_head,
                            tree=self.git("rev-parse", "HEAD^{tree}"), image=IMAGE,
                            out=self.root / "out" / "proof.json.gz")
        sig = proof.sign(packed, key)
        remote = self.root / "remote.git"
        subprocess.run(["git", "init", "-q", "--bare", str(remote)], check=True)
        ref = proof.push(packed, sig, str(remote), self.work)
        self.assertTrue(ref.startswith(proof.REF_PREFIX + pr_head + "/"))
        # A different process retries after the clock advances.
        with patch.dict(os.environ, GIT_AUTHOR_DATE="@1800000000 +0000", GIT_COMMITTER_DATE="@1800000000 +0000"):
            self.assertEqual(proof.push(packed, sig, str(remote), self.work), ref)
        oid = proof.git(remote, "rev-parse", ref)
        tree = proof.git(remote, "rev-parse", oid + "^{tree}")
        legacy = proof._commit_tree(remote, tree, "earlier push", date="@1700000000 +0000")
        proof.git(remote, "update-ref", ref, legacy, oid)
        self.assertEqual(proof.push(packed, sig, str(remote), self.work), ref)
        self.assertEqual(proof.git(remote, "rev-parse", ref), legacy)

        self.git("checkout", "-q", "main")
        self.commit({"src/b.py": "ok from main\n"})
        self.units(self.store, mode="enforce")
        self.git("merge", "-q", "--no-edit", "pr")
        taken = self.root / "taken"
        accepted = proof.take(str(remote), self.work, [pr_head], taken, repository="o/r",
                              allowed_signers=allowed, image=IMAGE, log=lambda *_: None)
        self.assertEqual([a["signer"] for a in accepted], ["bench@lit"])
        proved, ran = self.units(self.store, mode="plan", host=False, proofs=[taken])
        self.assertEqual(ran, [])
        self.assertEqual(sorted(proved["decisions"]), ["tests/test_ab.py"])  # read both sides' changes
        self.assertEqual(proved["reusable_by_proof"], 1)
        nothing = proof.take(str(remote), self.work, [pr_head], self.root / "none", repository="o/other",
                             allowed_signers=allowed, log=lambda *_: None)
        self.assertEqual(nothing, [])

        # A new signer earns nothing yet: with an audit book, everything it vouched for reruns
        # here, and each clean rerun goes on its record.
        book = self.root / "book.json"
        # NaN must never suppress the mandatory first audit or update its book.
        with self.assertRaisesRegex(ValueError, "audit-rate"):
            self.units(self.store, mode="enforce", host=False, proofs=[taken], audit_book=book,
                       audit_rate=float("nan"))
        self.assertFalse(book.exists())
        self.assertEqual(self.marker.read_text(), "")
        audited, ran = self.units(self.store, mode="enforce", host=False, proofs=[taken], audit_book=book)
        self.assertEqual(audited["audited"], 1)                  # tests/test_a.py, from the proof
        self.assertEqual(ran, ["a", "ab"])
        self.assertEqual(audited["signer_audits"], {"bench@lit": dict(ok=1, wrong=0)})
        self.assertEqual(proof.Book.load(book).data["bench@lit"]["clean"], 1)


@unittest.skipUnless(shutil.which("ssh-keygen"), "needs ssh-keygen")
class AgreementTests(unittest.TestCase):
    """Throwaway keys for three machines; two of them are allowed to sign."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.allowed = self.root / "allowed_signers"
        self.keys = {}
        for name in ("bench", "laptop", "ci"):
            key = self.root / name
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", name, "-f", str(key)], check=True)
            self.keys[name] = key
            with self.allowed.open("a") as out:
                out.write(f"{name}@lit {key.with_suffix('.pub').read_text()}")
        self.remote = self.root / "remote.git"
        subprocess.run(["git", "init", "-q", "--bare", str(self.remote)], check=True)
        self.repo = self.root / "repo"
        subprocess.run(["git", "init", "-q", str(self.repo)], check=True)

    def publish(self, signer, **unit):
        store = self.root / f"store-{signer}"
        (store / "unit" / "units").mkdir(parents=True, exist_ok=True)
        (store / "unit" / "units" / "a.json").write_text(json.dumps(record(**unit)))
        out = proof.pack(store, ["unit"], repository="o/r", commit=COMMIT, tree=TREE, image=IMAGE,
                         out=self.root / f"p-{signer}" / "proof.json.gz")
        proof.push(out, proof.sign(out, self.keys[signer]), str(self.remote), self.repo)

    def take(self, into="taken", **kw):
        log = []
        accepted = proof.take(str(self.remote), self.repo, [COMMIT], self.root / into, repository="o/r",
                              allowed_signers=self.allowed, image=IMAGE, log=log.append, **kw)
        return accepted, proof.vouchers(self.root / into, "unit", "tests/test_a.py"), log

    def test_what_two_machines_must_report_alike_leaves_out_timing(self):
        same = proof.agreement_key(record(read="x", seconds=1.0), "tests/test_a.py")
        self.assertEqual(same, proof.agreement_key(record(read="x", seconds=9.0), "tests/test_a.py"))
        self.assertNotEqual(same, proof.agreement_key(record(read="y"), "tests/test_a.py"))
        self.assertNotEqual(same, proof.agreement_key(record(read="x", exit_code=1), "tests/test_a.py"))

    def test_one_signer_is_not_enough_when_two_are_required(self):
        self.publish("bench", read="x")
        accepted, vouched, _ = self.take(quorum=2)
        self.assertEqual(len(accepted), 1)
        self.assertEqual(vouched, [])
        self.publish("laptop", read="x", seconds=3.0)
        _, vouched, _ = self.take(into="taken2", quorum=2)
        self.assertEqual(vouched, ["bench@lit", "laptop@lit"])

    def test_interrupted_refresh_withdraws_the_old_set_until_publication(self):
        self.publish("bench", read="x")
        self.assertEqual(self.take()[1], ["bench@lit"])
        self.publish("laptop", read="x")
        # Abort after records and signer rows have been written.
        with patch.object(proof.proof_index, "finish", side_effect=OSError("interrupted")):
            with self.assertRaisesRegex(OSError, "interrupted"):
                self.take(quorum=2)
        store = self.root / "taken"
        self.assertEqual(proof.vouchers(store, "unit", "tests/test_a.py"), [])
        self.assertEqual(self.take(quorum=2)[1], ["bench@lit", "laptop@lit"])

    def test_proof_refresh_keeps_plain_stores_and_respects_legacy_indexes(self):
        store = self.root / "local"
        name = "tests/test_a.py"
        directory = store / "unit"
        path = proof.unit_path(directory, name)
        proof.write_json(path, record())
        self.assertTrue(proof.proof_index.Index(directory).allows(name, path))
        proof.write_json(directory / proof.SIGNERS_INDEX, {name: ["bench@lit"]})
        legacy = proof.proof_index.Index(directory)
        self.assertTrue(legacy.allows(name, path))
        self.assertFalse(legacy.allows("not-signed"))
        self.assertFalse(legacy.allows(name, directory / "units/wrong.json"))
        self.take(into="local")
        self.assertTrue(path.exists())
        self.assertFalse(proof.proof_index.Index(directory).allows(name, path))
        with self.assertRaisesRegex(ValueError, "No passing records"):
            proof.pack(store, ["unit"], repository="o/r", commit=COMMIT, tree=TREE,
                       image=IMAGE, out=self.root / "ignored.gz")

    def test_recovery_does_not_reinstate_an_earlier_agreement(self):
        book = proof.Book()
        prior = datetime.now(timezone.utc) - timedelta(days=1)
        book.record("laptop@lit", False, now=prior)
        book.record("unrelated", False, now=prior)
        for who in ("bench", "laptop"):
            self.publish(who, read="x")
        self.take(book=book, quorum=2)
        store = self.root / "taken"
        name = "tests/test_a.py"

        def allowed():
            return proof.proof_index.Index(store / "unit", book).allows(name)

        data = json.loads((store / proof.proof_index.SNAPSHOT).read_text())
        self.assertEqual(set(data["audit_resets"]), {"laptop@lit"})
        snapshot = store / proof.proof_index.SNAPSHOT
        snapshot.write_text(json.dumps(dict(data, audit_resets=[])))
        self.assertFalse(allowed())
        snapshot.write_text(json.dumps(data))
        self.assertTrue(allowed())
        book.record_batch("laptop@lit", ok=20, wrong=0)
        self.assertTrue(allowed())
        # A second reset within the same clock tick invalidates the quorum.
        book.record("laptop@lit", False, now=prior)
        self.assertFalse(allowed())
        book.record_batch("laptop@lit", ok=20, wrong=0)
        self.assertFalse(allowed())
        self.take(book=book, quorum=2)
        self.assertTrue(allowed())
        # A missing marker cannot vouch for a signer with a reset history.
        self.take(quorum=2)
        self.assertFalse(allowed())

    def test_foreign_snapshot_is_not_overwritten_or_treated_as_plain(self):
        store = self.root / "taken"
        store.mkdir()
        path = store / proof.proof_index.SNAPSHOT
        path.write_text('{"kind":"another-tool"}')
        self.publish("bench", read="x")
        with self.assertRaisesRegex(ValueError, "Unknown proof store format"):
            self.take()
        self.assertEqual(path.read_text(), '{"kind":"another-tool"}')
        self.assertFalse(proof.proof_index.Index(store / "unit").allows("tests/test_a.py"))

    def test_signers_who_disagree_about_a_file_leave_it_to_run(self):
        self.publish("bench", read="x")
        self.publish("laptop", read="y")
        _, vouched, log = self.take()
        self.assertEqual(vouched, [])
        self.assertTrue(any("disagree" in line for line in log))

    def test_quorum_coverage_depends_on_all_records_in_either_order(self):
        name = "tests/test_a.py"
        a, b = "a" * 40, "b" * 40

        def publish(signer, ran, table):
            store = Path(tempfile.mkdtemp(dir=self.root))
            bundle = record(read=["100644", a])
            bundle["tracked"]["src/b.py"] = ["100644", b]
            unit = bundle["units"][name]
            unit["tracked"].append("src/b.py")
            unit["symbols"] = {"src/b.py": ["stable"]}
            if ran is not None:
                unit["symbols"]["src/a.py"] = ran
            proof.write_json(store / "unit/units/a.json", bundle)
            if table is not None:
                proof.write_json(proof.symbols_path(store / "unit", a), table)
            proof.write_json(proof.symbols_path(store / "unit", b), {"stable": "s"})
            out = proof.pack(store, ["unit"], repository="o/r", commit=COMMIT,
                             tree=TREE, image=IMAGE, out=store / "proof.json.gz")
            return out, proof.sign(out, self.keys[signer])

        table = {"f": "1", "g": "2"}
        first = publish("bench", ["g"], table)
        cases = [(["f"], None, None), (None, table, None), ([], table, None),
                 (["unknown"], table, None), (["f"], {"f": "changed", "g": "2"}, None),
                 (["f", "f"], table, ["f", "g"])]
        for i, (ran, symbols, combined) in enumerate(cases):
            second = publish("laptop", ran, symbols)
            for j, proofs in enumerate(([first, second], [second, first])):
                into = f"taken-{i}-{j}"
                with self.subTest(ran=ran, table=symbols, order=j), patch.object(proof, "fetch", return_value=proofs):
                    _, vouched, _ = self.take(into=into, quorum=2)
                    self.assertEqual(vouched, ["bench@lit", "laptop@lit"])
                    path = proof.unit_path(self.root / into / "unit", name)
                    reads = json.loads(path.read_text())["units"][name]["symbols"]
                    expected = {"src/b.py": ["stable"]}
                    if combined is not None:
                        expected["src/a.py"] = combined
                    self.assertEqual(reads, expected)

    def test_symbol_tables_are_written_once_per_selected_job(self):
        store = self.root / "store"
        oid = "d" * 40
        for job in ("unit", "integration"):
            for name in ("a", "b", "c"):
                bundle = record(name=name, read=["100644", oid])
                bundle["units"][name]["symbols"] = {"src/a.py": ["f"]}
                proof.write_json(store / job / "units" / f"{name}.json", bundle)
            proof.write_json(proof.symbols_path(store / job, oid), {"f": job})
        out = proof.pack(store, ["unit", "integration"], repository="o/r", commit=COMMIT,
                         tree=TREE, image=IMAGE, out=self.root / "proof.json.gz")
        for signer in ("bench", "laptop"):
            proof.push(out, proof.sign(out, self.keys[signer]), str(self.remote), self.repo)
        with patch.object(proof, "write_json", wraps=proof.write_json) as write:
            self.take(quorum=2)
            writes = [(path.parent.parent.name, value) for (path, value), _ in write.call_args_list
                      if path.parent.name == "symbols"]
        self.assertCountEqual(writes, [("unit", {"f": "unit"}), ("integration", {"f": "integration"})])
        self.take(into="waiting", quorum=3)
        self.assertFalse((self.root / "waiting").exists())

    def test_job_totals_are_stable_when_signatures_arrive_in_reverse_job_order(self):
        proofs = []
        store = self.root / "store"
        for job in ("web", "api"):
            proof.write_json(store / job / "units" / "sample.json", record())
            out = proof.pack(store, [job], repository="o/r", commit=COMMIT, tree=TREE,
                             image=IMAGE, out=self.root / job / "proof.json.gz")
            proofs.append((out, proof.sign(out, self.keys["bench"])))
        with patch.object(proof, "fetch", return_value=proofs):
            accepted, _, log = self.take()
        self.assertEqual(len(accepted), 2)
        self.assertEqual([line.split()[2] for line in log if line.startswith("Took ")], ["api", "web"])

    def test_a_failed_audit_drops_what_that_signer_signed_before_it(self):
        self.publish("bench", read="x")
        book = proof.Book()
        book.record("bench@lit", False, now=datetime.now(timezone.utc) + timedelta(seconds=1))
        accepted, vouched, log = self.take(book=book)
        self.assertEqual((accepted, vouched), ([], []))
        self.assertTrue(any("failed an audit" in line for line in log))

    def test_each_clean_streak_halves_a_signers_share_and_a_miss_resets_it(self):
        book = proof.Book(step=2, floor=0.2)
        self.assertEqual(book.share("bench@lit"), 1)
        for expected in (1, 0.5, 0.5, 0.25, 0.25, 0.2):
            book.record("bench@lit", True)
            self.assertEqual(book.share("bench@lit"), expected)
        book.record("bench@lit", False)
        self.assertEqual(book.share("bench@lit"), 1)
        self.assertIsNotNone(book.dropped_before("bench@lit"))
        self.assertEqual(book.share("laptop@lit"), 1)

    def test_the_book_round_trips_and_will_not_overwrite_a_newer_one(self):
        path, other = self.root / "book.json", self.root / "other.json"
        proof.book_pull(str(self.remote), self.repo, path)
        proof.book_pull(str(self.remote), self.repo, other)
        book = proof.Book.load(path)
        book.record("bench@lit", True)
        book.save(path)
        proof.book_push(path, str(self.remote), self.repo)
        self.assertEqual(proof.book_pull(str(self.remote), self.repo, self.root / "again.json").data["bench@lit"]["clean"], 1)
        stale = proof.Book.load(other)
        stale.record("bench@lit", False)
        stale.save(other)
        with self.assertRaises(subprocess.CalledProcessError):
            proof.book_push(other, str(self.remote), self.repo)
