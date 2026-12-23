"""Run install.sh the way a new user does, with releases that never leave this computer."""

import hashlib
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "install.sh"


@unittest.skipIf(os.name == "nt", "for Linux and macOS")
class InstallTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.home = self.root / "home"
        self.release("latest/download", "v9.9.9")
        self.release("download/v0.2.0", "v0.2.0")
        tools = self.root / "tools"
        tools.mkdir()
        self.tool("curl", 'while [ "$1" != -o ]; do shift; done\n'
                          f'cp "{self.root}/releases/${{3#https://github.com/CakeRepository/lit/releases/}}" "$2" 2>/dev/null || exit 22\n')
        self.machine("Linux", "x86_64")

    def release(self, place, version):
        folder = self.root / "releases" / place
        folder.mkdir(parents=True)
        rows = []
        for name in "lit-linux-amd64", "lit-linux-arm64", "lit-darwin-arm64":
            (folder / name).write_text(f"#!/bin/sh\necho 'lit {version} {name}'\n")
            rows.append(f"{hashlib.sha256((folder / name).read_bytes()).hexdigest()}  {name}\n")
        (folder / "SHA256SUMS").write_text("".join(rows))

    def tool(self, name, script):
        path = self.root / "tools" / name
        path.write_text("#!/bin/sh\n" + script)
        path.chmod(0o755)

    def machine(self, system, machine):
        self.tool("uname", f'if [ "$1" = -s ]; then echo {system}; else echo {machine}; fi\n')

    def install(self, code=0, **env):
        env = {"PATH": f"{self.root}/tools:{os.environ['PATH']}", "HOME": str(self.home), **env}
        # Piped, as the README has it.
        done = subprocess.run(["sh"], input=SCRIPT.read_text(), env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(done.returncode, code, done.stdout + done.stderr)
        return done.stdout + done.stderr

    def test_it_installs_the_newest_release_for_this_computer(self):
        place = self.home / ".local/bin"
        self.assertEqual(self.install(), f"Installed lit v9.9.9 lit-linux-amd64 as {place}/lit\n"
                         f'Put {place} on your PATH to run it as lit: export PATH="{place}:$PATH"\n')
        self.machine("Darwin", "arm64")
        said = self.install(PATH=f"{self.root}/tools:{os.environ['PATH']}:{place}")
        self.assertEqual(said, f"Installed lit v9.9.9 lit-darwin-arm64 as {place}/lit\n")
        self.assertEqual(os.listdir(place), ["lit"])

    def test_another_release_and_folder(self):
        folder = self.root / "my tools"
        self.assertIn(f"Installed lit v0.2.0 lit-linux-amd64 as {folder}/lit", self.install(LIT_VERSION="v0.2.0", LIT_DIR=str(folder)))

    def test_it_installs_nothing_that_is_not_what_was_published(self):
        self.install()
        installed = (self.home / ".local/bin/lit").read_text()
        (self.root / "releases/latest/download/lit-linux-amd64").write_text("something else\n")
        self.assertIn("lit-linux-amd64 does not match its checksum", self.install(code=1))
        self.assertIn("could not download https://github.com/CakeRepository/lit/releases/download/v7/lit-linux-amd64",
                      self.install(code=1, LIT_VERSION="v7"))
        self.machine("Linux", "riscv64")
        self.assertIn("there is no release for riscv64", self.install(code=1))
        self.machine("FreeBSD", "x86_64")
        self.assertIn("there is no release for FreeBSD", self.install(code=1))
        self.assertEqual((self.home / ".local/bin/lit").read_text(), installed)


if __name__ == "__main__":
    unittest.main()
