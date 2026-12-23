"""Run the real `lit init` in small repositories, against canned answers from GitHub."""

import json
import os
import re
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.parse import unquote, urlsplit

COMMIT, SUMS = "c" * 40, "5" * 64
CI = """name: CI
on:
  push:
    branches: [main]
  pull_request:
permissions:
  contents: read
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v5
      - run: ./test
"""
PULLS = CI.replace("  push:\n    branches: [main]\n", "")
TITLE = """name: Title
on: pull_request
jobs:
  title:
    runs-on: ubuntu-latest
    steps: [{uses: some/title-check@v1}]
"""
DEPLOY = """name: Deploy
on:
  push:
    branches: [main]
jobs:
  deploy: {runs-on: ubuntu-latest, steps: [{run: ./deploy}]}
"""
WRITTEN = f"""# Written by `lit init`. It gives this repository a merge queue: put the label `lit-ready` on a pull
# request, and lit tests it on top of main together with the others that are ready and lands
# exactly what passed. https://github.com/CakeRepository/lit#land-pull-requests
#
# After you add or rename a workflow with tests, delete this file and run this again:
#   lit init
name: lit

on:
  # lit starts this workflow itself, on the branch of a batch that has to be tested.
  workflow_dispatch:
  # The rest wakes lit up: the label, what becomes of a pull request that has it, a push, and a clock
  # for what no event tells. For most of these GitHub takes this file from the default branch.
  pull_request_target:
    types: [labeled, unlabeled, synchronize, edited, ready_for_review, converted_to_draft, closed]
  pull_request_review:
    types: [submitted]
  workflow_run:
    workflows: ["CI"]
    types: [completed]
  push:
    branches: ["main"]
  schedule:
    - cron: "41 * * * *"

jobs:
  # What a batch has to pass: the same as a pull request. No code of a pull request runs elsewhere.
  lit-ci:
    if: startsWith(github.ref, 'refs/heads/lit/flight/')
    uses: ./.github/workflows/ci.yml
    secrets: inherit
    permissions:
      contents: read

  land:
    needs: [lit-ci]
    if: >-
      always()
      && (!github.event.pull_request || github.event.label.name == 'lit-ready'
      || contains(github.event.pull_request.labels.*.name, 'lit-ready'))
      && (github.event.action != 'edited' || github.event.changes.base)
      && (github.event_name != 'pull_request_review' || (github.event.review.state == 'approved'
      && github.event.pull_request.head.repo.full_name == github.repository))
      && github.event.workflow_run.head_branch != 'main'
    runs-on: ubuntu-latest
    timeout-minutes: 10
    concurrency:
      group: lit-land
      queue: max
    permissions:
      actions: write
      checks: read
      contents: write
      issues: write
      pull-requests: write
      statuses: read
    steps:
      - uses: CakeRepository/lit/actions/batcher@{COMMIT} # v9.9.9
        with:
          version: v9.9.9
          checksums: {SUMS}
          token: ${{{{ github.token }}}}
          queue: lit
          dispatch: lit.yml
          needs: ${{{{ join(needs.*.result, ' ') }}}}
          context: "workflow:CI"
          land: squash
          # GitHub does not start these by itself for what this token lands.
          after: |
            ci.yml
            deploy.yml
"""


class GitHub(BaseHTTPRequestHandler):
    def do_POST(self):
        """The one thing it asks over GraphQL is whether the branch has a merge queue."""
        self.rfile.read(int(self.headers["Content-Length"]))
        self.do_GET()

    def do_GET(self):
        answer = self.server.answers.get(unquote(urlsplit(self.path).path), (404, {"message": "Not Found"}))
        code, body = answer if isinstance(answer, tuple) else (200, answer)
        raw = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *args):
        pass


@unittest.skipUnless(os.environ.get("LIT_BIN"), "drives the lit binary")
class InitTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.server = HTTPServer(("127.0.0.1", 0), GitHub)
        self.addCleanup(self.server.server_close)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.shutdown)
        release = dict(tag_name="v9.9.9", assets=[dict(name="SHA256SUMS", digest=f"sha256:{SUMS}")])
        self.about = dict(default_branch="main", private=False, has_pages=False,
                          allow_merge_commit=True, allow_squash_merge=True, allow_rebase_merge=True)
        self.server.answers = {
            "/repos/owner/repo": self.about,
            "/repos/owner/repo/rules/branches/main": [],
            "/repos/owner/repo/rules/branches/lit/train/main": [],
            "/repos/owner/repo/branches/main": dict(name="main", protected=False),
            "/repos/CakeRepository/lit/releases/latest": release,
            "/repos/CakeRepository/lit/commits/v9.9.9": dict(sha=COMMIT),
        }
        self.git("init", "-q", "-b", "main")
        self.git("remote", "add", "origin", "git@github.com:owner/repo.git")
        self.write(**{"ci.yml": CI, "title.yml": TITLE, "deploy.yml": DEPLOY})

    def git(self, *args):
        env = {**os.environ, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}
        return subprocess.run(["git", "-c", "user.name=a", "-c", "user.email=a@example.com", *args], cwd=self.root,
                              env=env, check=True, capture_output=True, text=True).stdout

    @property
    def place(self):
        return self.root / ".github/workflows"

    def write(self, **files):
        self.place.mkdir(parents=True, exist_ok=True)
        for name, text in files.items():
            (self.place / name).write_text(text)

    def rules(self, *rules, branch="main"):
        self.server.answers[f"/repos/owner/repo/rules/branches/{branch}"] = list(rules)

    def checks(self, *names, strict=False, app=15368):
        return dict(type="required_status_checks", parameters=dict(
            strict_required_status_checks_policy=strict,
            required_status_checks=[dict(context=n, integration_id=app) for n in names]))

    def init(self, *args, code=0):
        api = f"http://127.0.0.1:{self.server.server_port}"
        env = {**os.environ, "GITHUB_API_URL": api, "GITHUB_GRAPHQL_URL": f"{api}/graphql", "GH_TOKEN": "x", "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"}
        done = subprocess.run([os.environ["LIT_BIN"], "init", *args], cwd=self.root, env=env, capture_output=True,
                              text=True, timeout=60)
        self.assertEqual(done.returncode, code, done.stdout + done.stderr)
        return done.stderr if code else done.stdout

    def written(self):
        return (self.place / "lit.yml").read_text()

    def test_it_writes_the_workflow_and_adds_two_triggers(self):
        said = self.init()
        self.assertEqual(self.written(), WRITTEN)
        self.assertEqual((self.place / "ci.yml").read_text(),
                         CI.replace("on:\n", "on:\n  workflow_dispatch:\n  workflow_call:\n"))
        self.assertEqual((self.place / "deploy.yml").read_text(), DEPLOY.replace("on:\n", "on:\n  workflow_dispatch:\n"))
        self.assertEqual((self.place / "title.yml").read_text(), TITLE)
        self.assertIn("title.yml will not be run for a batch, and lit does not wait for it.", said)
        self.assertIn("lands them with squash merges", said)
        self.assertIn("gh pr create --label 'lit-ready'", said)
        self.assertEqual(self.init(code=1).count("lit is set up here already"), 1)

    def test_an_update_moves_the_pins_and_nothing_else(self):
        self.assertIn("There is no .github/workflows/lit.yml here", self.init("--update", code=1))
        self.init()
        mine = self.written().replace("land: squash", "land: merge  # mine").replace("name: lit\n", "name: lit\nenv: {version: x}\n")
        self.write(**{"lit.yml": mine})
        self.assertIn("runs lit v9.9.9 already", self.init("--update"))
        self.assertEqual(self.written(), mine)
        self.server.answers["/repos/CakeRepository/lit/releases/latest"] = dict(
            tag_name="v9.10.0", assets=[dict(name="SHA256SUMS", digest="sha256:" + "6" * 64)])
        self.server.answers["/repos/CakeRepository/lit/commits/v9.10.0"] = dict(sha="d" * 40)
        self.assertIn("would move .github/workflows/lit.yml from lit v9.9.9 to v9.10.0", self.init("--update", "--dry-run"))
        self.assertEqual(self.written(), mine)
        self.assertIn("moved .github/workflows/lit.yml from lit v9.9.9 to v9.10.0", self.init("--update"))
        self.assertEqual(self.written(), mine.replace(COMMIT, "d" * 40).replace(SUMS, "6" * 64).replace("v9.9.9", "v9.10.0"))
        self.write(**{"lit.yml": mine.replace("          version: v9.9.9\n", "")})
        self.assertIn("does not name a release of lit the way lit init writes it", self.init("--update", code=1))

    def test_it_names_no_release_without_the_queue(self):
        release = self.server.answers["/repos/CakeRepository/lit/releases/latest"]
        self.server.answers["/repos/CakeRepository/lit/commits/v0.1.28"] = dict(sha=COMMIT)
        release["tag_name"] = "v0.1.28"
        self.assertIn("v0.1.28, has no queue of its own yet", self.init(code=1))
        self.assertEqual((self.place / "ci.yml").read_text(), CI)
        self.server.answers["/repos/CakeRepository/lit/commits/v0.1.29"] = dict(sha=COMMIT)
        release["tag_name"] = "v0.1.29"
        self.assertIn("v0.1.29, has no queue of its own yet", self.init(code=1))
        self.assertEqual((self.place / "ci.yml").read_text(), CI)
        self.server.answers["/repos/CakeRepository/lit/commits/v0.1.30"] = dict(sha=COMMIT)
        release["tag_name"] = "v0.1.30"
        self.init()

    def test_a_repository_that_only_runs_some_actions(self):
        self.server.answers["/repos/owner/repo/actions/permissions"] = dict(enabled=True, allowed_actions="selected")
        self.assertIn("Add `CakeRepository/lit/actions/*` to them", self.init())

    def test_a_dry_run_changes_nothing(self):
        said = self.init("--dry-run")
        self.assertIn(WRITTEN, said)
        self.assertFalse((self.place / "lit.yml").exists())
        self.assertEqual((self.place / "ci.yml").read_text(), CI)
        # Later it still says whether something is in the way: to an administrator, say.
        self.init()
        (self.place / "lit.yml").write_text("# mine\n" + self.written())
        said = self.init("--dry-run")
        self.assertIn("lit.yml is there already, so nothing was changed. Nothing is in lit's way on main.", said)
        self.assertIn(WRITTEN, said)
        self.rules(dict(type="update"))
        self.assertIn("Only some people or apps may update main", self.init("--dry-run", code=1))
        self.assertTrue(self.written().startswith("# mine\n"))

    def test_it_looks_into_what_the_tests_call(self):
        """ci.yml calls the workflow with the tests, and that one uses an action of the repository."""
        calls = CI[:CI.index("    runs-on")] + "    uses: ./.github/workflows/tests.yml\n  far:\n    uses: some/where/.github/workflows/x.yml@v1\n"
        tests = """name: Tests
on: workflow_call
concurrency:
  group: tests-${{ github.event.number }}
  cancel-in-progress: true
jobs:
  unit:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v5
      - uses: ./.github/actions/ship
        with: {image: "${{ github.event_name != 'pull_request' }}"}
  e2e:
    if: github.event_name == 'pull_request'
    runs-on: ubuntu-latest
    steps: [{uses: actions/checkout@v5}, {run: ./e2e}]
"""
        action = "runs:\n  using: composite\n  steps:\n    - if: github.ref == 'refs/heads/main' && github.event_name == 'push'\n      run: ./ship\n      shell: bash\n"
        self.write(**{"ci.yml": calls, "tests.yml": tests})
        folder = self.root / ".github/actions/ship"
        folder.mkdir(parents=True)
        (folder / "action.yml").write_text(action)
        self.rules(self.checks("test / unit", "test / e2e"))
        self.assertIn("main requires `test / e2e`, and by an `if:` in tests.yml that job runs for pull requests and not for a batch", self.init(code=1))
        self.assertEqual((self.place / "tests.yml").read_text(), tests)
        self.about["private"] = True
        said, made = self.init("--pr-check", "test / e2e"), self.written()
        self.assertIn('pr-checks: "test / e2e"\n', made)
        self.assertIn(".github/workflows/tests.yml: put `|| github.ref` in its concurrency group", said)
        self.assertIn("  group: tests-${{ github.event.number || github.ref }}\n", (self.place / "tests.yml").read_text())
        self.assertIn("    tests.yml, line 12: with: {image: \"${{ github.event_name != 'pull_request' }}\"}\n", said)
        self.assertIn("The tests call `some/where/.github/workflows/x.yml@v1`, which lit init cannot look into.", said)
        # What it publishes after a push has to follow a landing too.
        self.assertIn("            ci.yml\n            deploy.yml\n", made)
        self.assertIn("    .github/actions/ship/action.yml, line 4: - if: github.ref ==", said[said.index("After a landing on main, lit starts ci.yml"):])

    def test_a_workflow_that_is_named_comes_on_top_of_those_that_a_push_starts(self):
        docs = DEPLOY.replace("Deploy", "Docs").replace("[main]", "[main]\n    paths: [docs/**]")
        self.write(**{"docs.yml": docs})
        self.assertIn("docs.yml runs for pushes to main that change certain files.", self.init())
        (self.place / "lit.yml").unlink()
        self.assertNotIn("docs.yml", self.init("--after", "docs.yml").split("Look at this first")[-1].split("How it works")[0])
        self.assertIn("            ci.yml\n            deploy.yml\n            docs.yml\n", self.written())

    def test_a_private_repository(self):
        self.about["private"] = True
        upgrade = 403, dict(message="Upgrade to GitHub Pro or make this repository public to enable this feature.")
        for branch in "main", "lit/train/main":
            self.server.answers[f"/repos/owner/repo/rules/branches/{branch}"] = upgrade
        said, made = self.init(), self.written()
        for line in "runs-on: ubuntu-slim", 'cron: "41 * * * *"', 'after: "deploy.yml"\n':
            self.assertIn(line, made)
        self.assertIn("ci.yml will not run again on main after a landing, which saves minutes", said)
        self.assertIn("Private repositories pay for Actions minutes.", said)
        self.assertIn("Its look every hour comes to about $1.50 a month.", said)

    def test_the_rules_of_the_branch_shape_the_workflow(self):
        self.rules(self.checks("test", "title"), self.checks("vercel", app=8329), dict(type="pull_request", parameters=dict(
            required_approving_review_count=1, allowed_merge_methods=["merge", "rebase"])))
        self.write(**{"lint.yml": CI.replace("CI", "Lint").replace("test:", "lint:")})
        said, made = self.init("--label", "land it"), self.written()
        self.assertIn('context: "workflow:CI"\n', made)  # `test` settles which one counts
        self.assertIn('pr-checks: "title"\n', made)
        self.assertIn("land: merge\n", made)
        self.assertIn('label: "land it"\n', made)
        self.assertIn("contains(github.event.pull_request.labels.*.name, 'land it')", made)
        self.assertIn("|| github.event.label.name == 'land it'\n", made)
        self.assertIn("      && github.event.state != 'pending'\n", made)
        self.assertIn("  # `vercel` comes from elsewhere.\n  status:\n  check_run:\n    types: [completed]\n", made)
        self.assertIn('workflows: ["CI", "Title"]\n', made)  # which reports `title`
        self.assertIn('cron: "11,26,41,56 * * * *"', made)
        self.assertIn("so lit also looks every 15 minutes", said)
        self.assertIn("main also requires `vercel`", said)
        self.assertIn("While its own checks run, lit runs ci.yml on top of main", said)
        self.assertIn("Once both have passed and they are approved, it lands them with merge commits.", said)

    def test_what_lit_cannot_tell_by_itself_it_says(self):
        """A rule it does not know, and conversations that have to be resolved, which GitHub tells no workflow."""
        self.rules(dict(type="code_scanning", parameters={}), dict(type="non_fast_forward"),
                   dict(type="pull_request", parameters=dict(required_review_thread_resolution=True)))
        self.server.answers["/repos/owner/repo/actions/permissions"] = dict(enabled=False)
        self.git("symbolic-ref", "HEAD", "refs/heads/lit")
        said = self.init()
        self.assertIn("main also has the rule `code scanning`, which lit init does not know.", said)
        self.assertIn("looks again when title.yml ends.", said)
        self.assertIn('workflows: ["CI", "Title"]\n', self.written())
        self.assertIn("main requires every conversation on a pull request to be resolved", said)
        self.assertIn("GitHub Actions is switched off for this repository", said)
        self.assertIn("There is a branch called `lit` here. Give it another name", said)

    def test_every_rule_about_merging_counts(self):
        def pulls(*methods):
            return dict(type="pull_request", parameters=dict(allowed_merge_methods=methods))
        self.rules(pulls("merge", "squash"), pulls("merge", "rebase"))
        self.assertIn("do not allow what --land squash asks for", self.init("--land", "squash", code=1))
        self.init()
        self.assertIn("land: merge\n", self.written())
        self.rules(pulls("squash"), pulls("merge"))
        self.assertIn("allows neither merge commits nor squash merging", self.init("--dry-run", code=1))

    def test_a_fork_has_to_be_meant(self):
        self.about.update(fork=True, parent=dict(full_name="upstream/repo"))
        said = self.init(code=1)
        self.assertIn("The remote `origin` is owner/repo, a fork of upstream/repo.", said)
        self.assertIn("--repository upstream/repo, or --repository owner/repo for the fork itself.", said)
        self.init("--repository", "owner/repo")

    def test_several_tests_and_another_branch(self):
        self.about["default_branch"] = "trunk"
        self.rules(branch="next")
        self.rules(branch="lit/train/next")
        self.server.answers["/repos/owner/repo/branches/next"] = dict(name="next")
        self.write(**{"unit_tests.yml": CI.replace("CI", "Unit: a & b").replace("name: Unit: a & b", 'name: "Unit: a & b"')})
        said = self.init("--branch", "next", "--test", "ci.yml", "--test", "unit_tests.yml", "--after", "deploy.yml")
        made = self.written()
        self.assertIn('workflows: ["CI", "Unit: a & b"]', made)
        self.assertIn("needs: [lit-ci, lit-unit_tests]", made)
        self.assertIn("context: |\n            workflow:CI\n            workflow:Unit: a & b\n", made)
        self.assertIn('branch: "next"\n', made)
        self.assertIn('after: "deploy.yml"\n', made)
        self.assertIn("into next", said)
        self.assertIn("on trunk for what wakes lit up, and on next for a batch", said)

    def test_odd_names_and_rights_reach_the_workflow_as_they_are(self):
        self.write(**{"Build and Test.yml": CI.replace("name: CI", "name: C/C++ CI").replace("  test:", "  land:"),
                      "Deploy Site.yml": DEPLOY})
        self.server.answers["/repos/owner/repo/actions/permissions/workflow"] = dict(default_workflow_permissions="write")
        shared = CI.replace("permissions:\n  contents: read\n", "").replace("  test:\n", "  test:\n    permissions: {checks: write}\n")
        self.write(**{"ci.yml": shared + "  more:\n    runs-on: ubuntu-latest\n    steps: [{uses: actions/checkout@v5}]\n"})
        self.init("--test", "Build and Test.yml", "--test", "ci.yml")
        made = self.written()
        self.assertIn('workflows: ["C/C\\\\+\\\\+ CI", "CI"]\n', made)  # GitHub reads these as patterns
        self.assertIn("workflow:C/C++ CI\n", made)
        self.assertIn("  lit-Build-and-Test:\n", made)
        self.assertIn("            Build and Test.yml\n            Deploy Site.yml\n            ci.yml\n", made)
        # A job of the tests has the name that lit's own job would have.
        self.assertIn("  land2:\n    needs: [lit-Build-and-Test, lit-ci]\n", made)
        # `more` may write here, since the repository's token can.
        [rights] = re.findall(r"uses: ./.github/workflows/ci.yml\n    secrets: inherit\n    permissions:\n((?:      .*\n)+)", made)
        self.assertIn("      statuses: write\n", rights)

    def test_jobs_that_a_batch_cannot_have_are_settled_beforehand(self):
        only = """  {}:
    if: github.event_name == 'pull_request'
    runs-on: ubuntu-latest
    steps: [{{uses: actions/checkout@v5}}, {{run: ./{}}}]
"""
        self.write(**{"ci.yml": CI + only.format("sizes", "sizes") + only.format("e2e", "e2e")})
        self.rules(self.checks("test", "e2e"))
        self.assertIn("main requires `e2e`, and by an `if:` in ci.yml that job runs for pull requests and not for a batch", self.init(code=1))
        said, made = self.init("--pr-check", "e2e"), self.written()
        self.assertIn("pr-checks: |\n            e2e\n            sizes\n", made)
        self.assertIn("`sizes` only runs for pull requests, by the `if:` of the job, so a batch goes without it.", said)

    def test_a_batch_goes_without_one_of_two_jobs_of_a_name(self):
        """It has to pass the `test` of ci.yml. more.yml has one for pull requests alone, and another job
        whose name only its matrix makes."""
        only = "    if: github.event_name == 'pull_request'\n    runs-on: ubuntu-latest\n    steps: [{uses: actions/checkout@v5}]\n"
        more = PULLS.replace("name: CI", "name: More").replace("  test:\n", "  unit:\n")
        more += f"  test:\n{only}  look:\n    name: look at ${{{{ matrix.page }}}}\n{only}" + TITLE[TITLE.index("  title:"):]
        self.write(**{"more.yml": more})
        self.init("--test", "ci.yml", "--test", "more.yml")
        self.assertIn("pr-checks: |\n            look at *\n            more.yml/test\n            title\n", self.written())

    def test_a_batch_goes_without_what_looks_at_the_pull_request(self):
        """Next to the tests, and with nothing that keeps it from running for a batch."""
        title = TITLE[TITLE.index("  title:"):]
        gate = "  all:\n    if: always()\n    needs: [test, title]\n    runs-on: ubuntu-latest\n    steps: [{run: ./look}]\n"
        self.write(**{"ci.yml": PULLS + title + gate})
        self.rules(self.checks("all"))
        said = self.init()
        self.assertIn('          # Checks of a pull request that a batch goes without.\n          pr-checks: "title"\n', self.written())
        self.assertIn("and see that a batch passes with that job skipped: `all` waits for it.", said)

    def test_a_batch_lends_no_job_more_than_a_pull_request(self):
        """`test` names no permissions. Where lit.yml calls ci.yml it has all that `release` asks for."""
        release = "  release:\n    permissions: {contents: write, id-token: write}\n    runs-on: ubuntu-latest\n    steps: [{uses: actions/checkout@v5}]\n"
        ci = CI.replace("permissions:\n  contents: read\njobs:", "# The tests.\njobs:") + release
        reads = "permissions:\n  contents: read\n  packages: read\n\n# The tests.\njobs:\n"
        rights = "/repos/owner/repo/actions/permissions/workflow"

        def said(text, token=None):
            (self.place / "lit.yml").unlink(missing_ok=True)
            self.write(**{"ci.yml": text})
            if token:
                self.server.answers[rights] = dict(default_workflow_permissions=token)
            return self.init(), reads in (self.place / "ci.yml").read_text()

        told, done = said(ci)
        self.assertIn("In a batch it has what these ask for, `contents: write`, `id-token: write`, with code that has not landed yet.", told)
        self.assertIn("An administrator who runs lit init has that done", told)
        self.assertFalse(done)
        told, done = said(ci, "read")
        self.assertIn("ci.yml: added `permissions:` at the top, so that `test` may do no more in a batch than for a pull request.", told)
        self.assertNotIn("names no permissions while", told)
        self.assertTrue(done)
        # What calls it says what it may do, and the usual token can be allowed to write.
        told, done = said(ci.replace("on:\n", "on:\n  workflow_call:\n"))
        self.assertIn("it has what these ask for, `contents: write`, `id-token: write`, with", told)
        self.assertFalse(done)
        told, done = said(ci, "write")
        self.assertIn("it has what these ask for, `id-token: write`, with", told)
        self.assertFalse(done)
        self.assertNotIn("permissions", said(ci.replace(", id-token: write", ""))[0])

    def test_what_lit_would_start_in_vain_after_a_landing(self):
        """By their `if:` no job of deploy.yml runs then, and so nothing that waits for it does."""
        waits = "name: {}\non: {{workflow_run: {{workflows: [{}], types: [completed]}}}}\njobs:\n  a: {{runs-on: ubuntu-latest, steps: [{{run: ./tell}}]}}\n"
        deploy = DEPLOY.replace("{runs-on", "{if: github.event_name == 'push', runs-on")
        self.write(**{"deploy.yml": deploy, "tell.yml": waits.format("Tell", "Deploy"), "last.yml": waits.format("Last", "Tell")})
        said = self.init()
        self.assertIn("lit could only start it as if by hand, and by their `if:` none of its jobs runs then.", said)
        self.assertIn("tell.yml starts when deploy.yml has run on main.", said)
        self.assertIn("last.yml starts when tell.yml has run on main.", said)
        self.assertIn('after: "ci.yml"\n', self.written())
        self.assertEqual((self.place / "deploy.yml").read_text(), deploy)
        (self.place / "lit.yml").unlink()
        said = self.init("--after", "deploy.yml", code=1)
        self.assertIn("lit starts deploy.yml as if by hand after a landing, and by their `if:` none of its jobs runs then.", said)
        self.assertFalse((self.place / "lit.yml").exists())

    def test_a_required_check_of_a_workflow_that_a_label_starts(self):
        slow = PULLS.replace("CI", "Slow").replace("  pull_request:\n", "  pull_request:\n    types: [labeled]\n")
        self.write(**{"slow.yml": slow.replace("test:", "e2e:")})
        self.rules(self.checks("test", "e2e"))
        self.assertIn("main requires `e2e` from slow.yml, which does not start for every pull request.", self.init(code=1))
        self.init("--pr-check", "e2e")
        self.assertIn('pr-checks: "e2e"\n', self.written())
        self.assertIn('workflows: ["CI", "Slow"]\n', self.written())
        (self.place / "lit.yml").unlink()
        self.init("--test", "ci.yml", "--test", "slow.yml")
        self.assertIn("needs: [lit-ci, lit-slow]\n", self.written())

    def test_a_workflow_that_stands_in_for_a_test_wakes_lit(self):
        """GitHub's documentation had it like that: where a filter leaves the test out, a second workflow passes."""
        only = PULLS.replace("  pull_request:\n", "  pull_request: {paths-ignore: [docs/**]}\n")
        skip = PULLS.replace("CI", "Skip").replace("  pull_request:\n", "  pull_request: {paths: [docs/**]}\n")
        runner = "uses: step-security/harden-runner@v2\n      - run: echo nothing to test"
        self.write(**{"ci.yml": only, "skip.yml": skip.replace("uses: actions/checkout@v5\n      - run: ./test", runner)})
        self.rules(self.checks("test"))
        said = self.init()
        self.assertIn("skip.yml reports the check of a test without doing its work, so a batch goes without it.", said)
        self.assertNotIn("skip.yml will not be run", said)
        self.assertNotIn("in skip.yml", said)
        self.assertIn('workflows: ["CI", "Skip"]\n', self.written())
        self.assertIn("needs: [lit-ci]\n", self.written())

    def test_a_name_that_nothing_goes_by(self):
        self.write(**{"ci.yml": PULLS + TITLE[TITLE.index("  title:"):]})
        said = self.init("--pr-check", "titel")
        self.assertIn("No job here goes by `titel`, and main requires no check of that name.", said)
        (self.place / "lit.yml").unlink()
        self.assertNotIn("No job here goes by", self.init("--pr-check", "title"))
        # The advice does not name a job of another test along with the one that is meant.
        (self.place / "lit.yml").unlink()
        self.write(**{"ci.yml": CI, "skip.yml": PULLS.replace("CI", "Skip").replace("uses: actions/checkout@v5", "uses: acme/act@v1")})
        self.assertIn("run lit init with --pr-check skip.yml/test.", self.init("--test", "ci.yml", "--test", "skip.yml"))
        (self.place / "lit.yml").unlink()
        self.init("--test", "ci.yml", "--pr-check", "About\nit", "--label", "land it")
        self.assertIn('#   lit init --test ci.yml --pr-check "About it" --label "land it"\nname: lit\n', self.written())

    def test_a_batch_is_one_run(self):
        upload = CI + "      - {uses: actions/upload-artifact@v6, with: {name: dist}}\n"
        self.write(**{"ci.yml": upload, "lint.yml": upload.replace("CI", "Lint").replace("test:", "lint:")})
        said = self.init("--test", "ci.yml", "--test", "lint.yml", code=1)
        self.assertIn("each upload an artifact called `dist`", said)
        self.assertFalse((self.place / "lit.yml").exists())
        # What only a job knows of itself can be another in each.
        upload = upload.replace("name: dist", 'name: "dist-${{ matrix.os }}"')
        gets = "      - uses: actions/download-artifact@v6\n"
        self.write(**{"ci.yml": upload + gets, "lint.yml": upload.replace("CI", "Lint").replace("test:", "lint:")})
        said = self.init("--test", "ci.yml", "--test", "lint.yml")
        self.assertIn("each upload an artifact called `dist-${{ matrix.os }}`. A batch runs them in one run, which can have each name once", said)
        self.assertIn("`test` in ci.yml downloads all artifacts of the run, and in a batch those of lint.yml are among them.", said)

    def test_tests_that_would_stop_each_other(self):
        group = "concurrency:\n  group: {}\n  cancel-in-progress: true\njobs:"
        usual = CI.replace("jobs:", group.format("${{ github.workflow }}-${{ github.ref }}"))
        self.write(**{"ci.yml": usual, "lint.yml": usual.replace("CI", "Lint")})
        said = self.init("--test", "ci.yml", "--test", "lint.yml")
        for name in "ci", "lint":
            self.assertIn(f"put `{name}-` in front of `github.workflow` in its concurrency group", said)
            self.assertIn("  group: %s-${{ github.workflow }}-${{ github.ref }}\n" % name, (self.place / f"{name}.yml").read_text())
        (self.place / "lit.yml").unlink()
        self.write(**{"ci.yml": CI.replace("jobs:", group.format("ci-${{ github.event.number }}"))})
        said = self.init("--test", "ci.yml")
        self.assertIn("put `|| github.ref` in its concurrency group", said)
        self.assertIn("  group: ci-${{ github.event.number || github.ref }}\n", (self.place / "ci.yml").read_text())
        (self.place / "lit.yml").unlink()
        self.write(**{"ci.yml": CI.replace("jobs:", group.format("lab"))})
        said = self.init("--test", "ci.yml", code=1)
        self.assertIn("All batches would share the concurrency group `lab` of ci.yml", said)
        self.assertIn("Use `ci-${{ github.ref }}` instead", said)

    def test_what_is_there_already_is_told_first(self):
        batcher = "name: Batcher\non: {workflow_run: {workflows: [CI], types: [completed]}}\njobs:\n  batch:\n    steps:\n      - uses: CakeRepository/lit/actions/batcher@abc\n"
        self.write(**{"batcher.yml": batcher, "more.yml": CI.replace("test:", "more:")})
        self.server.answers["/repos/owner/repo/branches/main"] = dict(name="main", protected=True, protection=dict(enabled=True))
        said = self.init("--test", "ci.yml")
        first = said[said.index("Look at this first"):].splitlines()
        self.assertIn("batcher.yml runs lit already. Delete it in the same commit", first[1])
        self.assertIn("Only an administrator can see all of the protection of main.", first[2])
        self.assertIn("more.yml goes by the name of another test", first[3])
        self.assertIn("needs: [lit-ci, lit-more]\n", self.written())
        self.assertEqual(self.written().count("workflow:CI"), 1)

    def test_a_merge_queue_of_the_old_kind(self):
        """GitHub lists it neither among the rules of the branch nor in its protection."""
        self.server.answers["/repos/owner/repo/branches/main"] = dict(name="main", protected=True)
        self.server.answers["/graphql"] = dict(data=dict(repository=dict(mergeQueue=None)))
        self.init("--dry-run")
        self.server.answers["/graphql"] = dict(data=dict(repository=dict(mergeQueue=dict(id="MQ_1"))))
        self.rules(self.checks("test", strict=True))
        said = self.init(code=1)
        self.assertIn("main uses GitHub's merge queue", said)
        self.assertIn("up to date before merging", said)  # everything at once

    def test_it_changes_nothing_where_lit_could_not_land(self):
        cases = [
            ("uses GitHub's merge queue", [dict(type="merge_queue")], "main", []),
            ("up to date before merging", [self.checks("test", strict=True)], "main", []),
            ("Only some people or apps may update main", [dict(type="update")], "main", []),
            ("covers lit's own branches", [dict(type="creation")], "lit/train/main", []),
            ("tests batches (code scanning, required status checks)",
             [self.checks("test"), dict(type="code_scanning")], "lit/train/main", []),
            ("cannot push past", [dict(type="pull_request", parameters={})], "main", ["--land", "push"]),
        ]
        for said, rules, branch, options in cases:
            with self.subTest(said):
                self.rules(*rules, branch=branch)
                self.assertIn(said, self.init(*options, code=1))
                self.rules(branch=branch)
        self.server.answers["/repos/owner/repo/branches/lit"] = dict(name="lit")
        self.assertIn("This repository has a branch called `lit`.", self.init(code=1))
        # One that had this name before.
        self.server.answers["/repos/owner/repo/branches/lit"] = dict(name="lit-tools")
        self.init("--dry-run")
        self.about.update(allow_merge_commit=False, allow_squash_merge=False)
        self.assertIn("allows neither merge commits nor squash merging", self.init(code=1))
        self.assertEqual(sorted(p.name for p in self.place.iterdir()), ["ci.yml", "deploy.yml", "title.yml"])
        self.assertEqual((self.place / "ci.yml").read_text(), CI)

    def test_it_says_what_is_missing(self):
        self.write(**{"lint.yml": CI.replace("CI", "Lint")})
        self.assertIn("lit init --test ci.yml --test lint.yml", self.init(code=1))
        self.write(**{"all of it.yml": CI.replace("CI", "All")})
        said = self.init("--label", "ship it", "--dry-run", code=1)
        self.assertIn('lit init --label "ship it" --dry-run --test "all of it.yml" --test ci.yml --test lint.yml', said)
        self.assertIn("argument --land", self.init("--land", "rebase", code=2))
        self.git("remote", "remove", "origin")
        self.assertIn("Name it with --repository OWNER/NAME", self.init(code=1))
        self.assertIn("Could not read owner/other: GitHub 404", self.init("--repository", "owner/other", code=1))


if __name__ == "__main__":
    unittest.main()
