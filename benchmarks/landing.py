"""Time a single reviewed PR from an existing receipt through the leased push.

python -m benchmarks.landing target/release/lit --open-prs 1000 --latency-ms 10

The REST server runs on loopback. Each request incurs the same simulated latency.
Both Git repositories are local. The clock excludes setup, lit run and verification.
"""

import argparse
import json
import os
from pathlib import Path
from statistics import median
import subprocess
import sys
import tempfile
import time
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from e2e_github import FakeGitHub, git


def measure(root, gh, args):
    repo = root / "batch.git"
    git(root, "init", "-q", "--bare", str(repo))
    tree = git(repo, "mktree", data=b"")
    base = git(repo, "commit-tree", tree, "-m", "base")
    blob = git(repo, "hash-object", "-w", "--stdin", data=b"change\n")
    tree = git(repo, "mktree", data=f"100644 blob {blob}\tfile\n".encode())
    head = git(repo, "commit-tree", tree, "-p", base, "-m", "topic")
    git(repo, "push", "-q", str(gh.remote), f"{base}:refs/heads/main", f"{head}:refs/pull/1/head")
    snapshot = dict(repository=gh.repository, branch="main", base=base, groups=[],
                    selection=dict(prs=[1], min_reviews=1),
                    changes=[dict(number=1, head=head, author="dev")])
    (root / "queue.json").write_text(json.dumps(snapshot))
    env = dict(os.environ, **gh.env(), GIT_ALLOW_PROTOCOL="file",
               LIT_PARITY_LAND_TARGET=str(gh.remote), SOURCE_DATE_EPOCH="1700000000")

    def invoke(*command):
        run = subprocess.run([args.lit, *command], cwd=root, capture_output=True, text=True, env=env)
        if run.returncode:
            raise RuntimeError(run.stderr)
        return run.stdout.strip().splitlines()[-1]

    receipt = invoke("run", "queue.json", "--repo", repo, "--state", "state",
                     "--test", "git", "rev-parse", "--verify", "HEAD:file")
    final = json.loads((root / receipt).read_text())["final"]
    pulls = [dict(number=n, state="open", draft=False, user=dict(login="dev"), base=dict(ref="main"),
                  head=dict(sha=head if n == 1 else f"{n:040x}")) for n in range(1, args.open_prs + 1)]

    def answer(raw):
        time.sleep(args.latency_ms / 1000)
        url = urlsplit(raw)
        path = url.path.removeprefix(f"/repos/{gh.repository}/")
        if path == "git/ref/heads/main":
            return 200, dict(object=dict(type="commit", sha=base))
        if path == "pulls":
            start = (int(parse_qs(url.query)["page"][0]) - 1) * 100
            return 200, pulls[start:start + 100]
        if path == "pulls/1":
            return 200, pulls[0]
        if path.endswith("/reviews"):
            sha = pulls[int(path.split("/")[1]) - 1]["head"]["sha"]
            return 200, [dict(user=dict(login="reviewer"), state="APPROVED", commit_id=sha)]
        return 404, {}

    gh.answer = answer
    times = []
    for _ in range(args.runs):
        git(gh.remote, "update-ref", "refs/heads/main", base)
        gh.calls.clear()
        start = time.perf_counter()
        landed = invoke("land", receipt, "--repo", repo)
        times.append(time.perf_counter() - start)
        if landed != final or gh.ref("refs/heads/main") != final:
            raise RuntimeError("Did not land the tested commit")
        print(f"{times[-1]:.3f}s, {len(gh.calls)} REST requests", flush=True)
    print(f"Median {median(times):.3f}s for 1 of {args.open_prs} PRs at {args.latency_ms} ms/request")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lit", type=Path)
    parser.add_argument("--open-prs", type=int, default=1000)
    parser.add_argument("--latency-ms", type=float, default=10)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    if args.open_prs < 1 or args.runs < 1 or args.latency_ms < 0:
        parser.error("Expected positive counts and a nonnegative latency")
    args.lit = args.lit.resolve()
    with tempfile.TemporaryDirectory() as tmp:
        gh = FakeGitHub(tmp)
        try:
            measure(Path(tmp), gh, args)
        finally:
            gh.close()
