"""The .NET program map: a class's key changes exactly when code it can reach changes.

Builds two tiny projects with the .NET SDK (skipped where there is none). The "tests" project declares its own
FactAttribute, which is all the map looks for, so no package restore is needed."""

from pathlib import Path
from hashlib import sha256
import json
import os
import random
import shutil
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import patch

from concurrent_merge import dotnet_units

LIB = """
namespace Lib;
public static class Math2 { public static int Add(int a, int b) => a + b; public static int Mul(int a, int b) => a * b; }
public abstract class Shape { public abstract int Area(); }
public sealed class Square : Shape { public int Side = 2; public override int Area() => Side * Side; }
public sealed class Unused { public int Ping() => 1; }
public sealed class Config { public Inner Inner { get; set; } = new(); }
public sealed class Inner { public int Value { get => 3; set { } } }
public static class Lookup { public static object? Make(string name) => System.Type.GetType(name); }
"""

TESTS = """
namespace Tests;
[System.AttributeUsage(System.AttributeTargets.Method)] public sealed class FactAttribute : System.Attribute { }
public class AddTests { [Fact] public void Adds() { if (Lib.Math2.Add(1, 2) != 3) throw new System.Exception(); } }
public class ShapeTests { [Fact] public void Area() { Lib.Shape s = new Lib.Square(); if (s.Area() != 4) throw new System.Exception(); } }
public class ConfigTests { [Fact] public void Named() { var t = typeof(Lib.Config); if (t == null) throw new System.Exception(); } }
public class LookupTests { [Fact] public void Looks() { Lib.Lookup.Make("Lib.Unused"); } }
public class DataTests { [Fact] public void Reads() { System.IO.File.ReadAllText("fixture.txt"); } }
"""

PROJECT = """<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net{major}.0</TargetFramework><Nullable>enable</Nullable><Deterministic>true</Deterministic></PropertyGroup>
  {extra}
</Project>"""


def sdk_major():
    if not shutil.which("dotnet"):
        return None
    try:
        out = subprocess.run(["dotnet", "--version"], capture_output=True, text=True, timeout=60).stdout.strip()
        return int(out.split(".")[0])
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None


MAJOR = sdk_major()


@unittest.skipUnless(MAJOR and MAJOR >= 10, "needs the .NET 10 SDK")
class ProgramMap(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix="lit-dotnet-test-"))
        cls.store = cls.root / "store"
        cls.tool = dotnet_units.tool(cls.store, None)

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.root, ignore_errors=True)

    def build(self, lib_source, test_source=TESTS, *, lib_properties="", reverse=False):
        work = Path(tempfile.mkdtemp(dir=self.root))
        (work / "Lib").mkdir()
        (work / "Tests").mkdir()
        (work / "Lib" / "Lib.cs").write_text(lib_source)
        (work / "Lib" / "Lib.csproj").write_text(PROJECT.format(major=MAJOR, extra=lib_properties))
        (work / "Tests" / "Tests.cs").write_text(test_source)
        (work / "Tests" / "Tests.csproj").write_text(PROJECT.format(
            major=MAJOR, extra='<ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup>'))
        done = subprocess.run(["dotnet", "build", str(work / "Tests"), "-v", "q", "-nologo", "-o", str(work / "out")],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout[-3000:])
        out = work / "out"
        own, _ = dotnet_units.own_assemblies(out, out / "Tests.dll")
        self.assertEqual(sorted(Path(p).name for p in own), ["Lib.dll", "Tests.dll"])
        if reverse:
            own.reverse()
        return dotnet_units.run_map(self.tool, out / "Tests.dll", own, ["fixture.txt"], work / "map.json")["units"]

    def keys(self, units):
        return {name: unit["key"] for name, unit in units.items()}

    def test_assembly_metadata_reaches_direct_indirect_and_dynamic_readers(self):
        lib = """using System.Reflection;
[assembly: AssemblyMetadata("Channel", "alpha")]
""" + LIB + """
public static class Release {
    public static object Read() => typeof(Release).Assembly.GetCustomAttributes<AssemblyMetadataAttribute>();
}
"""
        tests = TESTS + """
public class HelperTests { [Fact] public void Read() { Lib.Release.Read(); } }
public class DirectTests { [Fact] public void Read() { _ = typeof(Lib.Config).Assembly.CustomAttributes; } }
public class NameTests { [Fact] public void Read() { _ = typeof(Lib.Config).Assembly.GetName().Version; } }
public class IdTests { [Fact] public void Read() { _ = typeof(Lib.Config).Module.ModuleVersionId; } }
public class StaticTests { [Fact] public void Read() {
    _ = System.Attribute.IsDefined(typeof(Lib.Config).Assembly, typeof(System.ObsoleteAttribute));
} }
public class ProviderTests { [Fact] public void Read() {
    System.Reflection.ICustomAttributeProvider provider = typeof(Lib.Config).Assembly;
    _ = provider.GetCustomAttributes(false);
} }
"""
        before = self.keys(self.build(lib, tests))
        after = self.keys(self.build(lib.replace('"alpha"', '"beta"'), tests))
        self.assertEqual(set(before), set(after))
        self.assertEqual({n for n in before if before[n] != after[n]}, {
            "Tests.DirectTests", "Tests.HelperTests", "Tests.NameTests", "Tests.IdTests",
            "Tests.StaticTests", "Tests.ProviderTests", "Tests.LookupTests",
        })

    def test_qualified_type_names_track_identity_but_ignore_informational_stamps(self):
        tests = TESTS + """
public class QualifiedTests { [Fact] public void Read() { _ = typeof(Lib.Config).AssemblyQualifiedName; } }
public static class Label { public static string? Of(System.Type t) => t.FullName; }
public class GenericTests { [Fact] public void Read() {
    _ = Label.Of(typeof(System.Collections.Generic.List<Lib.Config>));
} }
"""

        def keys(version, stamp):
            properties = (f"<PropertyGroup><AssemblyVersion>{version}.0.0.0</AssemblyVersion>"
                          f"<InformationalVersion>{stamp}</InformationalVersion></PropertyGroup>")
            return self.keys(self.build(LIB, tests, lib_properties=properties))

        before = keys(1, "first")
        self.assertEqual(before, keys(1, "second"))
        after = keys(2, "first")
        self.assertEqual(before.keys(), after.keys())
        self.assertEqual({n for n in before if before[n] != after[n]}, {
            "Tests.QualifiedTests", "Tests.GenericTests", "Tests.LookupTests",
        })

    def test_module_startup_reaches_helpers_in_both_projects_and_keeps_call_order(self):
        # Each assembly has its own <Module>..cctor. None of these calls appear in a test body.
        first = "[System.Runtime.CompilerServices.ModuleInitializer] public static void First() => Set(1);"
        last = "[System.Runtime.CompilerServices.ModuleInitializer] public static void Last() => Set(2);"
        boot = """
public static class Boot {
    %s
    public static void Set(int value) => System.AppContext.SetSwitch("option", value == 1);
}
"""
        startup = boot % (first + last)
        baseline = self.keys(self.build(LIB + startup, TESTS + startup))
        changed = startup.replace("value == 1", "value == 2")
        for lib, tests in [(changed, startup), (startup, changed), (boot % (last + first), startup),
                           (startup, ""), ("", startup)]:
            with self.subTest(lib=lib, tests=tests):
                other = self.keys(self.build(LIB + lib, TESTS + tests))
                self.assertEqual(set(baseline), set(other))
                self.assertTrue(all(key != other[name] for name, key in baseline.items()))

        # An unrelated method edit still leaves an ordinary test reusable.
        noise = self.build(LIB.replace("a * b", "a * b + 1") + startup, TESTS + startup)
        self.assertEqual(baseline["Tests.AddTests"], noise["Tests.AddTests"]["key"])

    def test_duplicate_startup_helper_names_cannot_hide_either_implementation(self):
        # Projects sometimes compile their own copies of the same source.
        boot = """
public static class Bootstrap {
    [System.Runtime.CompilerServices.ModuleInitializer]
    public static void Start() => System.AppContext.SetSwitch("option", Enabled());
    static bool Enabled() => true;
}
"""
        tests = TESTS.replace("namespace Tests;", "namespace Lib;")
        changed = boot.replace("=> true;", "=> false;")
        key = self.build(LIB + boot, tests + boot)["Lib.AddTests"]["key"]
        for left, right in [(boot, changed), (changed, boot)]:
            self.assertNotEqual(key, self.build(LIB + left, tests + right)["Lib.AddTests"]["key"])

    def test_discovery_rejects_an_inherited_test_hidden_by_another_project_in_either_order(self):
        base = """
namespace Probe;
public class TheoryAttribute : System.Attribute { }
public abstract class Base { [Theory] public void Test() { } }
public class Derived : Base { }
public class Visible { [Theory] public void Test() { } }
"""
        for name in ("Base", "Derived"):
            with self.subTest(name=name):
                with self.assertRaisesRegex(RuntimeError, "Ambiguous .NET test type: Probe." + name):
                    self.build("namespace Probe; public class " + name + " { }", base)
                # Reverse the project list explicitly. A different assembly order
                # must not make an ambiguous test inventory look trustworthy.
                with self.assertRaisesRegex(RuntimeError, "Ambiguous .NET test type: Probe." + name):
                    self.build("namespace Probe; public class " + name + " { }", base, reverse=True)

    def test_a_legal_base_in_another_assembly_cannot_loop_in_the_name_index(self):
        # The actual chain is Tests.A -> Lib.B -> Lib.A. If the tests win the
        # name collision, their A replaces Lib.A in the index.
        library = "namespace Probe; public class A { } public class B : A { }"
        tests = """
namespace Probe;
public class FactAttribute : System.Attribute { }
public class Visible { [Fact] public void Check() { } }
public class A : B { }
"""
        with self.assertRaisesRegex(RuntimeError, "Ambiguous .NET test ancestry"):
            self.build(library, tests, reverse=True)

    def test_empty_discovery_is_not_a_passing_suite(self):
        with self.assertRaisesRegex(RuntimeError, "No .NET test classes discovered"):
            self.build(LIB, "namespace Tests; public class NoCases { }")

    def test_a_change_reruns_only_the_classes_that_reach_it(self):
        base = self.build(LIB)
        self.assertEqual(sorted(base), ["Tests.AddTests", "Tests.ConfigTests", "Tests.DataTests",
                                        "Tests.LookupTests", "Tests.ShapeTests"])
        changed = self.build(LIB.replace("a * b", "a * b + 1"))  # Mul: nobody calls it
        # Only the class that looks types up by name (and so depends on the whole program) sees it.
        self.assertEqual({n for n in base if base[n]["key"] != changed[n]["key"]}, {"Tests.LookupTests"})
        added = self.build(LIB.replace("=> a + b;", "=> b + a;"))
        moved = {n for n in base if base[n]["key"] != added[n]["key"]}
        self.assertIn("Tests.AddTests", moved)
        self.assertNotIn("Tests.ShapeTests", moved)
        self.assertNotIn("Tests.DataTests", moved)

    def test_a_virtual_override_of_a_created_type_counts(self):
        base = self.build(LIB)
        changed = self.build(LIB.replace("=> Side * Side;", "=> Side + Side;"))
        self.assertNotEqual(base["Tests.ShapeTests"]["key"], changed["Tests.ShapeTests"]["key"])
        self.assertEqual(base["Tests.AddTests"]["key"], changed["Tests.AddTests"]["key"])

    def test_a_type_named_as_data_counts_whole_with_its_member_types(self):
        base = self.build(LIB)
        changed = self.build(LIB.replace("get => 3;", "get => 4;"))  # Inner.Value, reached only by a serializer
        self.assertNotEqual(base["Tests.ConfigTests"]["key"], changed["Tests.ConfigTests"]["key"])

    def test_a_string_type_lookup_depends_on_the_whole_program(self):
        base = self.build(LIB)
        self.assertTrue(base["Tests.LookupTests"]["dynamic"])
        changed = self.build(LIB.replace("Ping() => 1", "Ping() => 2"))
        self.assertNotEqual(base["Tests.LookupTests"]["key"], changed["Tests.LookupTests"]["key"])
        self.assertEqual(base["Tests.AddTests"]["key"], changed["Tests.AddTests"]["key"])

    def test_a_data_file_belongs_to_the_classes_that_name_it(self):
        base = self.build(LIB)
        self.assertEqual(base["Tests.DataTests"]["files"], ["fixture.txt"])
        self.assertEqual(base["Tests.AddTests"]["files"], [])


# Stands in for `dotnet test`: each class it is asked to run reads the files that class's tests read.
FAKE_RUNNER = r"""
import os, sys
reads = {"Tests.DataTests": ["data/fixture.txt"], "Tests.AddTests": [], "Tests.ShapeTests": ["data"],
         "Tests.ConfigTests": [], "Tests.LookupTests": []}
names = [part.split("~")[1].rstrip(".") for part in sys.argv[sys.argv.index("--filter") + 1].split("|")] \
    if "--filter" in sys.argv else list(reads)
for name in names:
    for rel in reads[name]:
        if os.path.isdir(rel):
            os.listdir(rel)
        else:
            open(rel).read()
    if name == "Tests.ConfigTests":
        os.path.exists("data/optional.txt")
fail = os.environ.get("FAKE_FAIL")
sys.exit(1 if fail and fail in names else 0)
"""


@unittest.skipUnless(MAJOR and MAJOR >= 10 and shutil.which("strace"), "needs the .NET 10 SDK and strace")
class Records(unittest.TestCase):
    """refresh and sweep record each class alone; enforce then reruns exactly the classes whose inputs moved."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="lit-dotnet-record-"))
        self.addCleanup(shutil.rmtree, self.root, True)
        work = self.root / "repo"
        for d in ("Lib", "Tests", "data"):
            (work / d).mkdir(parents=True)
        (work / "Lib" / "Lib.cs").write_text(LIB)
        (work / "Lib" / "Lib.csproj").write_text(PROJECT.format(major=MAJOR, extra=""))
        (work / "Tests" / "Tests.cs").write_text(TESTS)
        (work / "Tests" / "Tests.csproj").write_text(PROJECT.format(
            major=MAJOR, extra='<ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup>'))
        (work / "data" / "fixture.txt").write_text("one")
        (work / "data" / "other.txt").write_text("x")
        (work / "runner.py").write_text(FAKE_RUNNER)
        (work / ".gitignore").write_text("out/\nbin/\nobj/\n")
        self.work = work
        self.git("init", "-q")
        self.commit()
        self.store = self.root / "store"

    def git(self, *args):
        subprocess.run(["git", "-C", str(self.work), *args], check=True, capture_output=True)

    def commit(self):
        self.git("add", "-A")
        self.git("-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "c", "--allow-empty")
        done = subprocess.run(["dotnet", "build", str(self.work / "Tests"), "-v", "q", "-nologo",
                               "-o", str(self.work / "out")], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout[-3000:])

    def run_units(self, mode):
        return dotnet_units.run_dotnet_units(
            self.store, "t", self.work, self.work / "out" / "Tests.dll",
            ["python3", "runner.py", "{filter}"], mode=mode, jobs=2)

    def test_command_arguments_can_change_the_verdict_without_a_rebuild(self):
        # The same text joined with spaces describes both argument lists.
        (self.work / "runner.py").write_text(
            "import sys\n"
            "sys.exit(0 if sys.argv[1:2] == ['new policy'] else 1)\n")
        self.commit()
        original = ["python3", "runner.py", "new policy", "{filter}"]
        changed = ["python3", "runner.py", "new", "policy", "{filter}"]

        def run(command, mode):
            return dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out/Tests.dll", command, mode=mode, jobs=2)

        self.assertEqual(run(original, "refresh")["recorded"], 5)
        path = self.store / "t/dotnet-record.json"
        before = path.read_bytes()
        self.assertNotIn(b"new policy", before)
        self.assertEqual(run(original, "enforce")["reused"], 5)
        for cmd in (changed, ["python3", "runner.py", "{filter}", "new policy"],
                    ["python3", "runner.py", "new policy", "", "{filter}"]):
            self.assertEqual(run(cmd, "plan")["reasons"], {"globals": 5})
        if os.environ.get("LIT_BIN"):
            from e2e_github import lit

            def native(command, mode, expected):
                result = lit(self.root, dict(LIT_PYTHON=str(self.root / "unavailable")),
                             "dotnet-units", "--store", "store", "--job", "t", "--workdir", "repo",
                             "--tests-dll", "repo/out/Tests.dll", "--run", command,
                             "--mode", mode, "--receipt", "result.json")
                self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
                return json.loads((self.root / "result.json").read_text())

            self.assertEqual(native("python3 runner.py 'new policy' {filter}", "enforce", 0)["reused"], 5)
            self.assertEqual(native("python3 runner.py new policy {filter}", "enforce", 1)["ran"], 5)
        self.assertEqual(run(changed, "enforce")["exit_code"], 1)
        self.assertEqual(path.read_bytes(), before)
        missed = run(changed, "refresh")
        self.assertEqual((missed["ran"], missed["recorded"], len(missed["failed"])), (5, 0, 5))
        self.assertEqual(json.loads(path.read_bytes())["classes"], {})
        self.assertEqual(run(original, "enforce")["ran"], 5)

    def test_assembly_version_change_reruns_a_failing_qualified_name_check(self):
        (self.work / "Tests/Tests.cs").write_text("""
namespace Probe;
public sealed class FactAttribute : System.Attribute { }
public class NameTests {
    [Fact] public static bool Check() => typeof(Lib.Config).AssemblyQualifiedName!.Contains("Version=1.0.0.0");
}
public class MathTests { [Fact] public static bool Check() => Lib.Math2.Add(1, 2) == 3; }
class Program {
    static int Main(string[] args) {
        var filter = string.Join(" ", args);
        if ((args.Length == 0 || filter.Contains("NameTests.")) && !NameTests.Check()) return 1;
        if ((args.Length == 0 || filter.Contains("MathTests.")) && !MathTests.Check()) return 1;
        return 0;
    }
}
""")
        tests = self.work / "Tests/Tests.csproj"
        tests.write_text(tests.read_text().replace("<PropertyGroup>", "<PropertyGroup><OutputType>Exe</OutputType>"))
        lib = self.work / "Lib/Lib.csproj"
        template = lib.read_text().replace("<PropertyGroup>", "<PropertyGroup><AssemblyVersion>1.0.0.0</AssemblyVersion>")
        lib.write_text(template)
        self.commit()

        def run(mode):
            return dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out/Tests.dll",
                ["dotnet", "out/Tests.dll", "{filter}"], mode=mode, jobs=1)

        self.assertEqual(run("sweep")["recorded"], 2)
        self.assertEqual(run("enforce")["reused"], 2)
        lib.write_text(template.replace("1.0.0.0", "2.0.0.0"))
        self.commit()
        self.assertEqual(subprocess.run(["dotnet", "out/Tests.dll"], cwd=self.work).returncode, 1)
        result = run("enforce")
        self.assertEqual(result["exit_code"], 1)
        self.assertEqual(result["run"], ["Probe.NameTests"])
        self.assertEqual(result["reused"], 1)

    def test_tracked_metadata_can_change_a_verdict_without_changing_file_contents(self):
        project = self.work / "Tests/Tests.csproj"
        project.write_text(project.read_text().replace(
            "<PropertyGroup>", "<PropertyGroup><OutputType>Exe</OutputType>"))
        (self.work / "Tests/Tests.cs").write_text("""
using System;
using System.IO;
namespace Probe;
public sealed class FactAttribute : Attribute {}
public class LengthTests {
    [Fact] public static bool Check() => new FileInfo("data/fixture.txt").Length == 3;
}
public class ModeTests {
    [Fact] public static bool Check() => File.ReadAllText("data/fixture.txt") == "one"
        && !File.GetUnixFileMode("data/fixture.txt").HasFlag(UnixFileMode.UserExecute);
}
public class LinkTests {
    [Fact] public static bool Check() => new FileInfo("data/alias").LinkTarget == "fixture.txt"
        && new FileInfo("data/other.txt").LinkTarget == null;
}
class Program {
    static int Main(string[] args) {
        string filter = string.Join(" ", args);
        if ((args.Length == 0 || filter.Contains("LengthTests.")) && !LengthTests.Check()) return 1;
        if ((args.Length == 0 || filter.Contains("ModeTests.")) && !ModeTests.Check()) return 1;
        if ((args.Length == 0 || filter.Contains("LinkTests.")) && !LinkTests.Check()) return 1;
        return 0;
    }
}
""")
        data = self.work / "data"
        sample, link = data / "fixture.txt", data / "alias"
        sample.chmod(0o644)
        link.symlink_to("fixture.txt")
        self.commit()

        def run(mode):
            return dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out/Tests.dll",
                ["dotnet", "out/Tests.dll", "{filter}"], mode=mode, jobs=2)

        def verify(expected):
            code = int(bool(expected))
            control = subprocess.run(["dotnet", "out/Tests.dll"], cwd=self.work)
            self.assertEqual(control.returncode, code)
            if os.environ.get("LIT_BIN"):
                from e2e_github import lit
                proc = lit(self.root, {}, "dotnet-units", "--store", "store", "--job", "t", "--workdir", "repo",
                           "--tests-dll", "repo/out/Tests.dll", "--run", "dotnet out/Tests.dll {filter}",
                           "--mode", "enforce", "--receipt", "result.json")
                self.assertEqual(proc.returncode, code, proc.stdout + proc.stderr)
                self.assertEqual(json.loads((self.root / "result.json").read_text())["run"], expected)
            result = run("enforce")
            self.assertEqual((result["exit_code"], result["run"]), (code, expected))

        self.assertEqual(run("sweep")["recorded"], 3)
        verify([])
        other = data / "other.txt"
        other.unlink()
        other.symlink_to("fixture.txt")
        verify(["Probe.LinkTests"])
        other.unlink()
        other.write_text("x")
        link.unlink()
        link.symlink_to("./fixture.txt")
        verify(["Probe.LinkTests"])
        link.unlink()
        link.symlink_to("fixture.txt")
        sample.chmod(0o755)
        verify(["Probe.LengthTests", "Probe.LinkTests", "Probe.ModeTests"])
        sample.chmod(0o644)
        sample.write_text("two")
        verify(["Probe.ModeTests"])
        sample.write_text("long")
        verify(["Probe.LengthTests", "Probe.LinkTests", "Probe.ModeTests"])
        sample.write_text("one")
        verify([])

        # A version 4 record can omit a failed readlink altogether.
        path = self.store / "t/dotnet-record.json"
        record = json.loads(path.read_text())
        record["version"] = 4
        del record["classes"]["Probe.LinkTests"]["files"]["stat:data/other.txt"]
        path.write_text(json.dumps(record))
        self.assertEqual(run("refresh")["recorded"], 3)
        verify([])

    def test_module_startup_can_change_a_passing_test_before_its_first_call(self):
        project = self.work / "Tests/Tests.csproj"
        project.write_text(project.read_text().replace(
            "<PropertyGroup>", "<PropertyGroup><OutputType>Exe</OutputType>"))
        (self.work / "Tests/Tests.cs").write_text("""
namespace Probe;
public sealed class FactAttribute : System.Attribute {}
public class SwitchTests {
    [Fact] public static bool Check() => Lib.Math2.Add(1, 2) == 3
        && System.AppContext.TryGetSwitch("enabled", out var value) && value;
}
class Program {
    static int Main() => SwitchTests.Check() ? 0 : 1;
}
""")
        lib = self.work / "Lib/Lib.cs"
        lib.write_text(LIB + """
public static class Bootstrap {
    [System.Runtime.CompilerServices.ModuleInitializer]
    public static void Start() => System.AppContext.SetSwitch("enabled", Enabled());
    static bool Enabled() => true;
}
""")
        self.commit()

        def run(mode):
            return dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out/Tests.dll",
                ["dotnet", "out/Tests.dll", "{filter}"], mode=mode, jobs=1)

        self.assertEqual(run("sweep")["recorded"], 1)
        self.assertEqual(run("enforce")["reused"], 1)
        lib.write_text(lib.read_text().replace("=> true;", "=> false;"))
        self.commit()
        self.assertEqual(subprocess.run(["dotnet", "out/Tests.dll"], cwd=self.work).returncode, 1)
        if os.environ.get("LIT_BIN"):
            from e2e_github import lit

            proc = lit(self.root, {}, "dotnet-units", "--store", "store", "--job", "t", "--workdir", "repo",
                       "--tests-dll", "repo/out/Tests.dll", "--run", "dotnet out/Tests.dll {filter}",
                       "--mode", "enforce", "--receipt", "result.json")
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertEqual(json.loads((self.root / "result.json").read_text())["run"], ["Probe.SwitchTests"])
        result = run("enforce")
        self.assertEqual(result["exit_code"], 1)
        self.assertEqual(result["run"], ["Probe.SwitchTests"])
        self.assertEqual(result["reused"], 0)

    def test_changed_informational_version_cannot_hide_a_real_failure(self):
        # Use a real .NET process for both the control and the filtered run. No test packages needed.
        (self.work / "Lib/Lib.cs").write_text("""
using System.Reflection;
public static class Release {
    public static string Version() => Assembly.GetExecutingAssembly()
        .GetCustomAttribute<AssemblyInformationalVersionAttribute>()!.InformationalVersion;
    public static int Value() => 7;
}
""")
        project = self.work / "Tests/Tests.csproj"
        project.write_text(project.read_text().replace(
            "<PropertyGroup>", "<PropertyGroup><OutputType>Exe</OutputType>"))
        (self.work / "Tests/Tests.cs").write_text("""
namespace Probe;
public sealed class FactAttribute : System.Attribute {}
public class VersionTests { [Fact] public static bool Read() => Release.Version().StartsWith("good"); }
public class OtherTests { [Fact] public static bool Read() => Release.Value() == 7; }
class Program {
    static int Main(string[] args) {
        string filter = string.Join(" ", args);
        if ((args.Length == 0 || filter.Contains("VersionTests.")) && !VersionTests.Read()) return 1;
        if ((args.Length == 0 || filter.Contains("OtherTests.")) && !OtherTests.Read()) return 1;
        return 0;
    }
}
""")
        lib = self.work / "Lib/Lib.csproj"
        lib.write_text(lib.read_text().replace(
            "<PropertyGroup>", "<PropertyGroup><InformationalVersion>good</InformationalVersion>"))
        self.commit()

        def run(mode):
            return dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out/Tests.dll",
                ["dotnet", "out/Tests.dll", "{filter}"], mode=mode, jobs=1)

        self.assertEqual(run("sweep")["recorded"], 2)
        self.assertEqual(run("enforce")["reused"], 2)
        lib.write_text(lib.read_text().replace("good", "bad"))
        self.commit()
        control = subprocess.run(["dotnet", "out/Tests.dll"], cwd=self.work)
        self.assertEqual(control.returncode, 1)
        result = run("enforce")
        self.assertEqual(result["run"], ["Probe.VersionTests"])
        self.assertEqual(result["reused"], 1)
        self.assertEqual(result["exit_code"], 1)

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "compares the binary with the reference")
    def test_native_store_parity_and_reuse_after_a_data_change(self):
        from e2e_github import lit

        def run(mode, rate="0", fail="", previous=None):
            args = ["dotnet-units", "--store", "store", "--job", "t", "--workdir", "repo",
                    "--tests-dll", "repo/out/Tests.dll", "--run", "python3 runner.py {filter}",
                    "--mode", mode, "--audit-rate", rate, "--jobs", "2", "--log", "test.log",
                    "--receipt", "receipt.json", "--list", "classes.txt"]
            if previous:
                args.extend(["--preserve-audits-from", previous])
            env = {"FAKE_FAIL": fail, "DOTNET_NOLOGO": "true", "PYTHONDONTWRITEBYTECODE": "1"}
            pair = lit(self.root, env, "parity", *args)
            self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
            native = lit(self.root, dict(env, LIT_PYTHON=str(self.root / "unavailable")), *args)
            self.assertEqual(native.returncode, int(bool(fail)), native.stdout + native.stderr)
            row = json.loads((self.root / "receipt.json").read_text())
            self.assertEqual((self.root / "classes.txt").read_text().splitlines(), row["run"])
            return row

        self.assertEqual(run("sweep")["recorded"], 5)
        self.assertEqual(run("enforce")["reused"], 5)
        # Old records can look complete even when the trace reader lost a file.
        path = self.store / "t/dotnet-record.json"
        current = json.loads(path.read_text())
        self.assertEqual(current["version"], 6)
        for version in (2, 3, 4, 5):
            path.write_text(json.dumps(dict(current, version=version)))
            self.assertEqual(run("enforce")["ran"], 5)
        self.assertEqual(run("refresh")["recorded"], 5)
        self.assertEqual(run("enforce")["reused"], 5)
        shutil.copyfile(self.store / "t/dotnet-record.json", self.root / "prior.json")
        self.assertEqual(run("refresh", "1", "Tests.DataTests")["failed"], ["Tests.DataTests"])
        paired = run("enforce", "1", "Tests.DataTests", "prior.json")
        self.assertEqual((paired["ran"], paired["audited"], paired["reasons"]["new"]), (5, 4, 1))
        self.assertIn("Tests.DataTests", paired["audit_handoff"]["previous_audits"])
        self.assertNotIn("Tests.DataTests", paired["audit_handoff"]["current_audits"])
        self.assertEqual(run("refresh")["run"], ["Tests.DataTests"])
        (self.work / "data/fixture.txt").write_text("changed")
        (self.work / "data/optional.txt").write_text("now present")
        self.commit()
        self.assertEqual(run("plan")["reasons"], {"files": 3, "reusable": 2})
        self.assertEqual(run("enforce")["run"], ["Tests.ConfigTests", "Tests.DataTests", "Tests.ShapeTests"])

    def test_preserve_audits_replays_both_samples_on_one_build(self):
        # Move ConfigTests from the smaller of the first two draws to the larger.
        # The rate is identical in every selection, regardless of the fixture commit.
        commit = subprocess.check_output(["git", "-C", self.work, "rev-parse", "HEAD"], text=True).strip()
        draw = random.Random(commit).random
        a, b = draw(), draw()
        rate = max(a, b)
        prior = self.root / "prior.json"
        record = self.store / "t/dotnet-record.json"

        def select(previous=None):
            return dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out" / "Tests.dll",
                ["python3", "runner.py", "{filter}"], audit_rate=rate, preserve_audits_from=previous)

        with patch.dict(os.environ, FAKE_FAIL="Tests.AddTests" if a < b else ""):
            first = self.run_units("sweep")
        old = select()
        prior.write_bytes(record.read_bytes())
        with patch.dict(os.environ, FAKE_FAIL="" if a < b else "Tests.AddTests"):
            last = self.run_units("sweep")
        before = record.read_bytes()
        with patch.dict(os.environ, FAKE_FAIL="Tests.ConfigTests"):
            current = select()
            paired = select(prior)
        earlier_audits = set(old["run"]) - set(first["failed"])
        current_audits = set(current["run"]) - set(last["failed"])
        self.assertIn("Tests.ConfigTests", earlier_audits - current_audits)
        self.assertEqual((current["exit_code"], paired["exit_code"]), (0, 1))
        self.assertEqual(paired["run"], sorted(set(current["run"]) | earlier_audits))
        self.assertEqual(paired["reasons"], current["reasons"])
        self.assertEqual(paired["audited"], paired["ran"] - len(last["failed"]))
        self.assertEqual(paired["audit_handoff"], dict(
            previous_sha256=sha256(prior.read_bytes()).hexdigest(), current_sha256=sha256(before).hexdigest(),
            producer_commit=commit, newly_reusable=first["failed"],
            previous_audits=sorted(earlier_audits), current_audits=sorted(current_audits)))
        self.assertEqual(record.read_bytes(), before)

        # Even a semantically identical file with different bytes is not this input.
        prior.write_bytes(prior.read_bytes() + b"\n")
        with self.assertRaisesRegex(ValueError, "exact previous"):
            select(prior)

    def test_newly_covered_class_needs_a_pass_from_the_refresh(self):
        with patch.dict(os.environ, FAKE_FAIL="Tests.DataTests"):
            self.assertEqual(self.run_units("sweep")["failed"], ["Tests.DataTests"])
        prior = self.root / "prior.json"
        record = self.store / "t/dotnet-record.json"
        prior.write_bytes(record.read_bytes())
        self.assertEqual(self.run_units("refresh")["recorded"], 1)
        mixed = json.loads(record.read_bytes())
        mixed["classes"]["Tests.DataTests"]["commit"] = "a" * 40
        record.write_text(json.dumps(mixed))
        with self.assertRaisesRegex(ValueError, "Newly reusable"):
            dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out" / "Tests.dll",
                ["python3", "runner.py", "{filter}"], audit_rate=0.02, preserve_audits_from=prior)

    def test_interrupted_audit_cannot_restore_a_failed_class(self):
        all_classes = set(self.run_units("sweep")["run"])
        prior = self.root / "prior.json"
        prior.write_bytes((self.store / "t/dotnet-record.json").read_bytes())
        selected = set()

        def interrupt(template, names, workdir, output_dir, tracked, content, log, jobs, done, slowest):
            self.assertEqual(len(names), 2)
            selected.update(names)
            done(names[0], 0, {}, 1.0)
            done(names[1], 1, {}, 1.0)
            raise InterruptedError

        draws = iter([0, 0, 1, 1, 1])
        with patch.object(dotnet_units, "record_classes", interrupt), self.assertRaises(InterruptedError):
            dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out" / "Tests.dll",
                ["python3", "runner.py", "{filter}"], mode="refresh", audit_rate=0.5, rng=draws.__next__)
        plan = self.run_units("plan")
        self.assertEqual(plan["predicted_reusable"], len(all_classes - selected))
        with self.assertRaisesRegex(ValueError, "exact previous"):
            dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out" / "Tests.dll",
                ["python3", "runner.py", "{filter}"], audit_rate=1, preserve_audits_from=prior)
        self.assertEqual(set(self.run_units("enforce")["run"]), selected)
        self.assertEqual(set(self.run_units("refresh")["run"]), selected)
        self.assertEqual(self.run_units("enforce")["ran"], 0)

    def test_duplicate_project_type_cannot_hide_a_failing_class_behind_a_passing_one(self):
        from e2e_github import lit

        project = self.work / "Tests" / "Tests.csproj"
        project.write_text(project.read_text().replace("<PropertyGroup>", "<PropertyGroup><OutputType>Exe</OutputType>"))
        (self.work / "Tests" / "Tests.cs").write_text("""
namespace Probe;
public class FactAttribute : System.Attribute { }
public class RedCases { [Fact] public static bool Expected() => false; }
public class GreenCases { [Fact] public static bool Works() => true; }
class Program {
    static int Main(string[] args) {
        var filter = string.Join(" ", args);
        if ((args.Length == 0 || filter.Contains("RedCases.")) && !RedCases.Expected()) return 7;
        return 0;
    }
}
""")
        (self.work / "Lib" / "Lib.cs").write_text("namespace Probe; public class RedCases { }")
        self.commit()
        self.assertEqual(subprocess.run(["dotnet", "out/Tests.dll"], cwd=self.work).returncode, 7)
        for mode in ("sweep", "refresh", "enforce", "plan"):
            with self.subTest(mode=mode):
                result = lit(self.root, {}, "dotnet-units", "--store", "store", "--job", "t",
                             "--workdir", "repo", "--tests-dll", "repo/out/Tests.dll",
                             "--run", "dotnet out/Tests.dll {filter}", "--mode", mode,
                             "--receipt", "receipt.json", "--list", "selection.txt")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Ambiguous .NET test type: Probe.RedCases", result.stderr)
                self.assertFalse((self.root / "receipt.json").exists())
                self.assertFalse((self.root / "selection.txt").exists())
                self.assertFalse((self.store / "t/dotnet-record.json").exists())

    def test_broken_recording_stops_dispatch_and_enforcement_still_runs_every_class(self):
        from e2e_github import lit

        # Run a real class and damage only its evidence. With one worker,
        # failure to read the first trace must prevent a second launch.
        first = self.run_units("sweep")
        self.assertEqual(first["recorded"], 5)
        wrapper = self.root / "strace"
        wrapper.write_text("""#!/bin/sh
set -eu
previous=''
for part do
    if [ "$previous" = -o ]; then trace="$part"; break; fi
    previous="$part"
done
"$REAL_STRACE" "$@"
echo ran >> "$STARTS"
echo '14 openat(AT_FDCWD, "data", O_RDONLY <unfinished ...>' >> "$trace"
""")
        wrapper.chmod(0o755)
        starts = self.root / "starts"
        env = dict(REAL_STRACE=shutil.which("strace"), STARTS=str(starts),
                   PATH=str(self.root) + os.pathsep + os.environ["PATH"])
        result = lit(self.root, env, "dotnet-units", "--store", "store", "--job", "t",
                     "--workdir", "repo", "--tests-dll", "repo/out/Tests.dll",
                     "--run", "python3 runner.py {filter}", "--mode", "sweep",
                     "--jobs", "1", "--receipt", "receipt.json")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Incomplete or empty .NET trace", result.stderr)
        self.assertEqual(starts.read_text().splitlines(), ["ran"])
        self.assertFalse((self.root / "receipt.json").exists())
        self.assertEqual(self.run_units("enforce")["run"], first["run"])

    def test_cannot_start_retests_if_withdrawing_passes_fails(self):
        self.run_units("sweep")
        with patch.object(dotnet_units, "write_json", side_effect=OSError("write failed")), \
                patch.object(dotnet_units, "record_classes") as start, self.assertRaises(OSError):
            self.run_units("sweep")
        start.assert_not_called()

    @unittest.skipUnless(os.environ.get("LIT_BIN"), "checks the native writer")
    def test_native_writer_withdraws_passes_before_the_first_test(self):
        from e2e_github import lit

        # Observe the record as the first process sees it, before a worker can report a result.
        observer = self.root / "observe.py"
        observer.write_text(
            "import runpy\n"
            "from pathlib import Path\n"
            "root = Path(__file__).parent\n"
            "snapshot = root / 'first.json'\n"
            "if not snapshot.exists() and (root / 'store/t/dotnet-record.json').exists():\n"
            "    snapshot.write_bytes((root / 'store/t/dotnet-record.json').read_bytes())\n"
            "runpy.run_path('runner.py')\n")

        def observe(mode):
            return dotnet_units.run_dotnet_units(
                self.store, "t", self.work, self.work / "out/Tests.dll",
                ["python3", "../observe.py", "{filter}"], mode=mode, jobs=1)

        self.assertEqual(observe("sweep")["recorded"], 5)
        self.assertEqual(observe("plan")["predicted_reusable"], 5)
        for mode in ("refresh", "sweep"):
            with self.subTest(mode=mode):
                result = lit(self.root, dict(LIT_PYTHON=str(self.root / "unavailable")),
                             "dotnet-units", "--store", "store", "--job", "t", "--workdir", "repo",
                             "--tests-dll", "repo/out/Tests.dll", "--run", "python3 ../observe.py {filter}",
                             "--mode", mode, "--jobs", "1", "--audit-rate", "1")
                self.assertEqual(result.returncode, 0, result.stderr)
                first = self.root / "first.json"
                self.assertEqual(json.loads(first.read_text())["classes"], {})
                first.unlink()
                self.assertEqual(observe("plan")["predicted_reusable"], 5)
        (self.work / "data/fixture.txt").write_text("changed")
        self.commit()
        self.assertEqual(observe("enforce")["run"], ["Tests.DataTests"])

    def check_executable(self, mode, native, expected=0):
        if native:
            from e2e_github import lit

            result = lit(self.root, dict(LIT_PYTHON=str(self.root / "unavailable")),
                         "dotnet-units", "--store", "store", "--job", "t", "--workdir", "repo",
                         "--tests-dll", "repo/out/Tests.dll", "--run", "dotnet out/Tests.dll {filter}",
                         "--mode", mode, "--jobs", "1", "--receipt", "receipt.json")
            self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
            row = json.loads((self.root / "receipt.json").read_text())
        else:
            row = dotnet_units.run_dotnet_units(self.store, "t", self.work, self.work / "out/Tests.dll",
                                                 ["dotnet", "out/Tests.dll", "{filter}"], mode=mode, jobs=1)
        self.assertEqual(row["exit_code"], expected)
        return row

    def test_repository_listing_distinguishes_kinds_and_name_boundaries(self):
        (self.work / "Tests/Tests.cs").write_text("""
using System;
using System.IO;
namespace Tests;
public sealed class FactAttribute : Attribute { }
public class ShapeTests {
    [Fact] public static bool Check() => Directory.GetFiles(Path.GetFullPath("cases")).Length == 2;
}
public class OtherTests {
    [Fact] public static bool Check() => true;
}
class Program {
    static int Main(string[] args) {
        var filter = string.Join(" ", args);
        return (args.Length == 0 || filter.Contains("ShapeTests.")) && !ShapeTests.Check() ? 8 : 0;
    }
}
""")
        project = self.work / "Tests/Tests.csproj"
        project.write_text(project.read_text().replace("<PropertyGroup>", "<PropertyGroup><OutputType>Exe</OutputType>"))
        cases = self.work / "cases"
        cases.mkdir()
        a, b = cases / "a", cases / "b"
        a.touch()
        b.touch()
        self.commit()
        command = ["dotnet", "out/Tests.dll"]

        check = self.check_executable
        for writer in ([False, True] if os.environ.get("LIT_BIN") else [False]):
            reader = not writer and bool(os.environ.get("LIT_BIN"))
            self.git("add", "-A", "--", "cases")
            self.assertEqual(check("sweep", writer)["recorded"], 2)
            b.write_text("edited")
            self.assertEqual(check("enforce", reader)["reused"], 2)
            b.unlink()
            b.mkdir()
            (b / "child").touch()
            self.git("add", "-A", "--", "cases")
            self.assertEqual(subprocess.run(command, cwd=self.work).returncode, 8)
            self.assertEqual(check("enforce", reader, 8)["run"], ["Tests.ShapeTests"])
            (b / "child").unlink()
            b.rmdir()
            joined = cases / "a\nb"
            a.rename(joined)
            self.git("add", "-A", "--", "cases")
            self.assertEqual(subprocess.run(command, cwd=self.work).returncode, 8)
            self.assertEqual(check("enforce", reader, 8)["run"], ["Tests.ShapeTests"])
            joined.rename(a)
            b.symlink_to("a")
            self.git("add", "-A", "--", "cases")
            self.assertEqual(check("enforce", reader)["run"], ["Tests.ShapeTests"])
            b.unlink()
            b.touch()
            self.git("add", "-A", "--", "cases")
            self.assertEqual(check("enforce", reader)["reused"], 2)

            # A names-only record cannot establish the previous kinds, even with the same names.
            path = self.store / "t/dotnet-record.json"
            old = json.loads(path.read_text())
            old["classes"]["Tests.ShapeTests"]["files"]["dir:cases"] = dotnet_units.text_sha("a\nb")
            path.write_text(json.dumps(old))
            self.assertEqual(check("enforce", reader)["run"], ["Tests.ShapeTests"])

    def test_relative_lookups_keep_the_callers_directory(self):
        # Both the checkout and output contain a decoy with the same name.
        # Editing the real file does not change the directory listing.
        (self.work / "Tests/Tests.cs").write_text("""
using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
namespace Tests;
public sealed class FactAttribute : Attribute { }
static class Reader {
    [DllImport("libc")] static extern int openat(int fd, string path, int flags);
    public static bool Read(int fd) {
        using var file = new SafeFileHandle((IntPtr)openat(fd, "sample.txt", 0), true);
        using var reader = new StreamReader(new FileStream(file, FileAccess.Read));
        return reader.ReadToEnd() == "one";
    }
    public static bool InDirectory() {
        using var dir = new SafeFileHandle((IntPtr)openat(-100, "test files", 0), true);
        return Read((int)dir.DangerousGetHandle());
    }
}
public class HandleTests {
    [Fact] public static bool Check() => Reader.InDirectory();
}
public class WorkingTests {
    [Fact] public static bool Check() {
        var before = Environment.CurrentDirectory;
        Environment.CurrentDirectory = "test files";
        try { return Reader.Read(-100); }
        finally { Environment.CurrentDirectory = before; }
    }
}
public class OtherTests {
    [Fact] public static bool Check() => File.ReadAllText("data/other.txt") == "x";
}
class Program {
    static int Main(string[] args) {
        var filter = string.Join(" ", args);
        if ((args.Length == 0 || filter.Contains("HandleTests.")) && !HandleTests.Check()) return 7;
        if ((args.Length == 0 || filter.Contains("WorkingTests.")) && !WorkingTests.Check()) return 7;
        if ((args.Length == 0 || filter.Contains("OtherTests.")) && !OtherTests.Check()) return 8;
        return 0;
    }
}
""")
        project = self.work / "Tests/Tests.csproj"
        project.write_text(project.read_text().replace("<PropertyGroup>", "<PropertyGroup><OutputType>Exe</OutputType>"))
        sample = self.work / "test files/sample.txt"
        sample.parent.mkdir()
        sample.write_text("one")
        (self.work / "sample.txt").write_text("decoy")
        self.commit()
        (self.work / "out/sample.txt").write_text("decoy")

        run = self.check_executable
        for writer in ([False, True] if os.environ.get("LIT_BIN") else [False]):
            reader = not writer and bool(os.environ.get("LIT_BIN"))
            self.assertEqual(run("sweep", writer)["recorded"], 3)
            self.assertEqual(run("enforce", reader)["reused"], 3)
            sample.write_text("two")
            try:
                self.assertEqual(subprocess.run(["dotnet", "out/Tests.dll"], cwd=self.work).returncode, 7)
                self.assertEqual(run("enforce", reader, 7)["run"], ["Tests.HandleTests", "Tests.WorkingTests"])
            finally:
                sample.write_text("one")

    def test_output_observations_survive_the_store_round_trip(self):
        (self.work / "Tests/Tests.cs").write_text("""
using System;
using System.IO;
namespace Tests;
public sealed class FactAttribute : Attribute { }
public class OptionTests {
    [Fact] public static bool Check() => !File.Exists(Path.Combine(AppContext.BaseDirectory, "extra.json"));
}
public class ListingTests {
    [Fact] public static bool Check() => Directory.GetFiles(Path.Combine(AppContext.BaseDirectory, "cases")).Length == 1;
}
public class XmlTests {
    [Fact] public static bool Check() => File.ReadAllText(Path.Combine(AppContext.BaseDirectory, "case.xml")) == "<ok/>";
}
class Program {
    static int Main(string[] args) {
        var filter = string.Join(" ", args);
        if ((args.Length == 0 || filter.Contains("OptionTests.")) && !OptionTests.Check()) return 7;
        if ((args.Length == 0 || filter.Contains("ListingTests.")) && !ListingTests.Check()) return 8;
        if ((args.Length == 0 || filter.Contains("XmlTests.")) && !XmlTests.Check()) return 9;
        return 0;
    }
}
""")
        project = self.work / "Tests/Tests.csproj"
        project.write_text(project.read_text().replace("<PropertyGroup>", "<PropertyGroup><OutputType>Exe</OutputType>"))
        self.commit()
        out = self.work / "out"
        (out / "cases").mkdir()
        (out / "cases/first.txt").write_text("one")
        (out / "case.xml").write_text("<ok/>")
        command = ["dotnet", "out/Tests.dll"]

        run = self.check_executable
        # Each implementation must also be able to enforce the other's observations.
        for writer in ([False, True] if os.environ.get("LIT_BIN") else [False]):
            reader = not writer and bool(os.environ.get("LIT_BIN"))
            self.assertEqual(run("sweep", writer)["recorded"], 3)
            self.assertEqual(run("enforce", reader)["reused"], 3)
            (out / "cases/first.txt").write_text("new contents")
            (out / "unrelated.txt").write_text("unused")
            self.assertEqual(run("enforce", reader)["reused"], 3)
            for name, code, selected in [("extra.json", 7, "Tests.OptionTests"),
                                         ("cases/next.txt", 8, "Tests.ListingTests"),
                                         ("case.xml", 9, "Tests.XmlTests")]:
                with self.subTest(name=name, native_writer=writer):
                    path = out / name
                    path.write_text("two")
                    try:
                        self.assertEqual(subprocess.run(command, cwd=self.work).returncode, code)
                        self.assertEqual(run("enforce", reader, code)["run"], [selected])
                    finally:
                        if name == "case.xml":
                            path.write_text("<ok/>")
                        else:
                            path.unlink()
            (out / "unrelated.txt").unlink()

    def test_each_class_keeps_only_what_it_read(self):
        swept = self.run_units("sweep")
        self.assertEqual((swept["ran"], swept["recorded"], swept["exit_code"]), (5, 5, 0))
        record = json.loads((self.store / "t" / "dotnet-record.json").read_text())
        files = {n: c["files"] for n, c in record["classes"].items()}
        self.assertIn("repo:data/fixture.txt", files["Tests.DataTests"])
        self.assertNotIn("repo:data/fixture.txt", files["Tests.AddTests"])
        self.assertIn("dir:data", files["Tests.ShapeTests"])
        self.assertEqual(files["Tests.ConfigTests"].get("absent:data/optional.txt")
                         or files["Tests.ConfigTests"].get("stat:data/optional.txt"), "missing")

        self.assertEqual(self.run_units("enforce")["ran"], 0)

        (self.work / "data" / "fixture.txt").write_text("two")
        self.commit()
        self.assertEqual(self.run_units("enforce")["run"], ["Tests.DataTests"])

        (self.work / "data" / "new.txt").write_text("n")   # a new entry in a listed directory
        (self.work / "data" / "optional.txt").write_text("o")   # a path one class found missing
        self.commit()
        self.assertEqual(set(self.run_units("enforce")["run"]),
                         {"Tests.DataTests", "Tests.ShapeTests", "Tests.ConfigTests"})

    def test_a_failing_class_is_not_recorded_and_the_rest_are(self):
        os.environ["FAKE_FAIL"] = "Tests.AddTests"
        self.addCleanup(os.environ.pop, "FAKE_FAIL", None)
        swept = self.run_units("sweep")
        self.assertEqual((swept["exit_code"], swept["failed"], swept["recorded"]), (1, ["Tests.AddTests"], 4))
        os.environ.pop("FAKE_FAIL")
        self.assertEqual(self.run_units("enforce")["run"], ["Tests.AddTests"])
        refreshed = self.run_units("refresh")
        self.assertEqual((refreshed["run"], refreshed["recorded"]), (["Tests.AddTests"], 1))
        self.assertEqual(self.run_units("enforce")["ran"], 0)


class RecordingWindow(unittest.TestCase):
    def test_recorder_errors_do_not_start_the_queue_during_shutdown(self):
        names = [f"Class{n:02}" for n in range(32)]
        for stage in ("trace", "checkpoint"):
            for jobs in (1, 4):
                with self.subTest(stage=stage, jobs=jobs):
                    started, finished = [], []
                    first_wave = threading.Barrier(jobs, timeout=10)

                    def run(template, selected, everything, cwd, log, trace):
                        name, = selected
                        started.append(name)
                        if name in names[:jobs]:
                            first_wave.wait()
                        trace.write_text(f'14 openat(AT_FDCWD<{Path(cwd).resolve().as_posix()}>, "data", O_RDONLY) = 3\n')
                        if stage == "trace":
                            trace.write_text('14 openat(AT_FDCWD, "data", O_RDONLY <unfinished ...>\n')
                        finished.append(name)
                        return 0, 0.1

                    def save(*args):
                        raise OSError("cannot checkpoint")

                    expected = ValueError if stage == "trace" else OSError
                    message = "Incomplete or empty" if stage == "trace" else "cannot checkpoint"
                    with tempfile.TemporaryDirectory() as root, patch.object(dotnet_units, "run_tests", run):
                        with self.assertRaisesRegex(expected, message):
                            dotnet_units.record_classes([], names, root, root, set(), {}, None, jobs, save)
                    self.assertCountEqual(started, names[:jobs])
                    self.assertCountEqual(finished, started)

    def test_failed_tests_do_not_stop_recording_or_change_serial_priority(self):
        names = ["A", "B", "C", "D"]
        for jobs in (0, 1, 3, 9):
            with self.subTest(jobs=jobs):
                results = []

                def run(template, selected, everything, cwd, log, trace):
                    trace.write_text(f'14 openat(AT_FDCWD<{Path(cwd).resolve().as_posix()}>, "data", O_RDONLY) = 3\n')
                    return int(selected == ["D"]), 0.1

                def save(name, code, inputs, seconds):
                    results.append((name, code))

                with tempfile.TemporaryDirectory() as root, patch.object(dotnet_units, "run_tests", run):
                    dotnet_units.record_classes([], names, root, root, set(), {}, None, jobs, save, ["D", "C"])
                expected = [("D", 1), ("C", 0), ("A", 0), ("B", 0)]
                self.assertCountEqual(results, expected)
                if jobs <= 1:
                    self.assertEqual(results, expected)


class Inputs(unittest.TestCase):
    def test_preserving_audits_requires_enforcement_and_a_finite_positive_rate(self):
        for mode, rate in [("refresh", 1), ("sweep", 1), ("plan", 1), ("enforce", 0),
                           ("enforce", float("nan")), ("enforce", float("inf")), ("enforce", 1.1)]:
            with self.subTest(mode=mode, rate=rate), self.assertRaisesRegex(ValueError, "requires enforce"):
                dotnet_units.run_dotnet_units("store", "job", ".", "test.dll", ["runner", "{filter}"],
                                              mode=mode, audit_rate=rate, preserve_audits_from="prior.json")

    def test_filter_names_whole_classes(self):
        self.assertEqual(dotnet_units.class_filter(["N.B", "N.A"]),
                         "FullyQualifiedName~N.A.|FullyQualifiedName~N.B.")

    @unittest.skipUnless(os.name == "posix", "requires POSIX filenames and symlinks")
    def test_directory_descriptors_scope_hits_misses_and_interleaved_calls(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            out = root / "out"
            out.mkdir()
            (root / "files").mkdir()
            (root / "files/a").write_text("a")
            trace = root / "trace"
            trace.write_text(
                f'1 openat(6<{root.as_posix()}/files>, "a", O_RDONLY <unfinished ...>\n'
                f'2 openat(6<{out.as_posix()}>, "a", O_RDONLY) = 7<{out}/a>\n'
                f'2 statx(AT_FDCWD<{root.as_posix()}/files>, "b", 0, 0, 0) = -1 ENOENT (missing)\n'
                f'1 <... openat resumed>) = 9<{root}/files/a>\n'
                f'2 openat(6<{out.as_posix()}>, "../files/c", O_RDONLY) = -1 ENOENT (missing)\n'
                f'3 openat(6<{root.as_posix()}/files>, "{out.as_posix()}/optional", O_RDONLY) = -1 ENOENT (missing)\n')
            found = dotnet_units.traced_inputs(trace, root, out, {"files/a"}, {"a": "copy"})
            self.assertEqual(set(found), {"repo:files/a", "out:a", "absent:files/b",
                                          "absent:files/c", "out-absent:optional"})

    def test_an_unresolved_directory_descriptor_cannot_certify_a_class(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            log = root / "trace"
            for fd in ("AT_FDCWD", "7", "7<not-absolute>", "7<>", "7</unfinished"):
                with self.subTest(fd=fd), self.assertRaises(ValueError):
                    log.write_text('1 access("/somewhere", F_OK) = 0\n'
                                   f'2 openat({fd}, "a", O_RDONLY) = 8\n')
                    dotnet_units.traced_inputs(log, root, root / "out", {"a"}, {})

    def test_denied_access_and_failed_readlink_observe_a_tracked_file(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            for call, result in (('access("a", X_OK)', "EACCES"), ('readlink("a", 0x123, 256)', "EINVAL"),
                                 (f'readlinkat(AT_FDCWD<{root.as_posix()}>, "a", 0x123, 256)', "EINVAL")):
                with self.subTest(call=call):
                    path = root / "a"
                    path.touch()
                    path.chmod(0o644)
                    log = root / "t.log"
                    log.write_text(f"12 {call} = -1 {result} (failure)\n")
                    files = dotnet_units.traced_inputs(log, root, root / "out", {"a"}, {})
                    self.assertEqual(set(files), {"stat:a"})
                    path.chmod(0o755)
                    self.assertNotEqual(files["stat:a"], dotnet_units.current_digest("stat:a", root, {"a"}, {}))

    @unittest.skipUnless(os.name == "posix", "requires POSIX filenames and symlinks")
    def test_tracked_link_identity_survives_a_missing_target(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            link = root / "alias"
            self.assertEqual(dotnet_units.current_digest("absent:alias", root, set(), {}), "missing")
            link.symlink_to("gone")
            self.assertEqual(dotnet_units.current_digest("absent:alias", root, {"alias"}, {}), "present")
            first = dotnet_units.current_digest("stat:alias", root, {"alias"}, {})
            self.assertNotIn("gone", first)
            link.unlink()
            link.symlink_to("./gone")
            second = dotnet_units.current_digest("stat:alias", root, {"alias"}, {})
            self.assertNotEqual(first, second)
            (root / "gone").touch()
            self.assertNotEqual(second, dotnet_units.current_digest("stat:alias", root, {"alias"}, {}))

    @unittest.skipUnless(os.name == "posix", "requires POSIX filenames and symlinks")
    def test_tracked_names_are_literal_and_match_the_output_listing_format(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            cases = root / "cases"
            cases.mkdir()
            (cases / "a\rb").touch()
            (cases / "b").touch()
            subprocess.run(["git", "add", "cases"], cwd=root, check=True)
            tracked = dotnet_units.tracked_files(root)
            self.assertEqual(tracked, {"cases/a\rb", "cases/b"})

            def listing():
                return dotnet_units.current_digest("dir:cases", root, tracked, {})

            def output():
                return dotnet_units.output_inputs(cases, [], cases / "Tests.dll")[1][""]

            files = listing()
            self.assertEqual(files, "dir:v2:" + dotnet_units.text_sha("fa\rb\0fb"))
            self.assertEqual(files, output())
            (cases / "b").unlink()
            (cases / "b").symlink_to("a\rb")
            self.assertNotEqual(listing(), files)
            self.assertEqual(listing(), output())
            (cases / "b").unlink()
            self.assertNotEqual(listing(), files)
            (cases / "b").touch()
            (cases / "scratch").touch()
            self.assertEqual(listing(), files)
            self.assertNotEqual(output(), files)

    def test_output_directory_membership_is_local_and_includes_entry_kinds(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            out = root / "out"
            cases = out / "cases"
            cases.mkdir(parents=True)

            def snapshot():
                return dotnet_units.output_inputs(out, [], out / "Tests.dll")[1]

            log = root / "trace"
            log.write_text(
                f'1 openat(AT_FDCWD, "{cases}", O_RDONLY|O_DIRECTORY) = 4\n'
                '1 newfstatat(4, "", {st_mode=S_IFDIR|0755}, AT_EMPTY_PATH) = 0\n')
            empty = snapshot()
            seen = dotnet_units.traced_inputs(log, root, out, set(), empty)
            self.assertEqual(seen, {"out:cases": empty["cases"]})
            (out / "elsewhere").touch()
            self.assertEqual(snapshot()["cases"], empty["cases"])
            (cases / "a").touch()
            (cases / "b").touch()
            files = snapshot()
            self.assertNotEqual(files["cases"], empty["cases"])
            (cases / "b").unlink()
            (cases / "b").mkdir()
            self.assertNotEqual(snapshot()["cases"], files["cases"])
            (cases / "b").rmdir()
            (cases / "a").rename(cases / "a\nfb")
            self.assertNotEqual(snapshot()["cases"], files["cases"])
            cases.rename(out / "other")
            self.assertEqual(dotnet_units.current_digest("out:cases", root, set(), snapshot()), "missing")

    def test_output_misses_cover_both_roots_and_files_without_a_content_digest(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            out = root / "out"
            out.mkdir()
            log = root / "trace"
            log.write_text(
                '1 access("optional", F_OK) = -1 ENOENT (No such file or directory)\n'
                f'2 openat(AT_FDCWD, "{out}/folder/data.pdb", O_RDONLY <unfinished ...>\n'
                '2 <... openat resumed>) = -1 ENOTDIR (Not a directory)\n')
            before = dotnet_units.output_inputs(out, [], out / "Tests.dll")[1]
            seen = dotnet_units.traced_inputs(log, root, out, set(), before)
            self.assertEqual(seen, {"absent:optional": "missing", "out-absent:optional": "missing",
                                    "out-absent:folder/data.pdb": "missing"})
            (out / "optional").mkdir()
            (out / "folder").mkdir()
            (out / "folder/data.pdb").touch()
            after = dotnet_units.output_inputs(out, [], out / "Tests.dll")[1]
            for key in seen:
                self.assertEqual(dotnet_units.current_digest(key, root, set(), before), "missing")
                self.assertEqual(dotnet_units.current_digest(key, root, set(), after),
                                 "present" if key.startswith("out-absent:") else "missing")
            log.write_text('1 newfstatat(4, "", {st_mode=S_IFDIR|0755}, AT_EMPTY_PATH) = 0\n')
            with self.assertRaises(ValueError):
                dotnet_units.traced_inputs(log, root, out, set(), after)

    def test_interleaved_threads_retain_reads_absences_and_directory_listings(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            (root / "a").write_text("first")
            out = root / "out"
            out.mkdir()
            log = root / "t.log"
            log.write_text(
                f'12 openat(AT_FDCWD, "{root}/a", O_RDONLY <unfinished ...>\n'
                f'13 newfstatat(AT_FDCWD, "{root}/b",  <unfinished ...>\n'
                f'14 openat(AT_FDCWD, "{root}", O_RDONLY|O_DIRECTORY) = 4\n'
                '13 <... newfstatat resumed>0x123, 0) = -1 ENOENT (No such file or directory)\n'
                '12 <... openat resumed>) = 3\n'
                f'12 openat(AT_FDCWD<{out.as_posix()}>, "settings.json", O_RDONLY <unfinished ...>\n'
                '12 <... openat resumed>) = 5\n')
            (out / "settings.json").write_text("{}")
            inputs = dotnet_units.traced_inputs(log, root, out, {"a"}, {"settings.json": "s1"})
            self.assertEqual(set(inputs), {"repo:a", "absent:b", "dir:", "out:settings.json"})
            (root / "a").write_text("second")
            (root / "b").touch()
            for key, recorded in inputs.items():
                self.assertNotEqual(recorded, dotnet_units.current_digest(key, root, {"a", "b"}, {"settings.json": "s2"}))

    def test_interrupted_call_tracks_possible_read_or_absence(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            (root / "a").write_text("first")
            out = root / "out"
            out.mkdir()
            log = root / "t.log"
            log.write_text(
                f'15 openat(AT_FDCWD, "{root}/a", O_RDONLY <unfinished ...>\n'
                f'13 access("{root}/b", F_OK) = ? ERESTARTSYS (interrupted)\n'
                f'14 openat(AT_FDCWD, "{out}/settings", O_RDONLY) = ?\n'
                '15 <... openat resumed>)           = ?\n')
            inputs = dotnet_units.traced_inputs(log, root, out, {"a"}, {})
            self.assertEqual(set(inputs), {"repo:a", "absent:b", "out:settings"})
            (root / "a").write_text("second")
            (root / "b").touch()
            for key, digest in inputs.items():
                self.assertNotEqual(digest, dotnet_units.current_digest(key, root, {"a", "b"}, {"settings": "new"}))

    def test_incomplete_or_unreadable_trace_cannot_record_empty_dependencies(self):
        with tempfile.TemporaryDirectory() as d:
            log = Path(d) / "trace"
            with self.assertRaises(OSError):
                dotnet_units.traced_inputs(log, d, Path(d) / "out", set(), {})
            other = '10 access("/outside", F_OK) = 0\n'
            start = '12 openat(AT_FDCWD, "a", O_RDONLY <unfinished ...>\n'
            end = '12 <... openat resumed>) = 5\n'
            for text in ("", "garbage", other + start, other + end, other + start + start,
                         other + start + end.replace("openat", "stat"), other + start + end[:-2]):
                with self.subTest(text=text), self.assertRaises(ValueError):
                    log.write_text(text)
                    dotnet_units.traced_inputs(log, d, Path(d) / "out", set(), {})

    def test_traced_inputs_keep_repository_and_content_files_outside_build_output(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            (root / "scripts").mkdir()
            (root / "scripts" / "a.sh").write_text("a")
            out = root / "agent" / "bin" / "Debug"
            out.mkdir(parents=True)
            (out / "settings.json").write_text("{}")
            log = root / "t.log"
            log.write_text(
                f'12 openat(AT_FDCWD, "{root}/scripts/a.sh", O_RDONLY|O_CLOEXEC) = 3\n'
                f'12 openat(AT_FDCWD, "{root}/scripts", O_RDONLY|O_DIRECTORY) = 4\n'
                f'12 openat(AT_FDCWD, "{root}/agent/bin/x.dll", O_RDONLY) = 4\n'
                f'12 openat(AT_FDCWD<{out.as_posix()}>, "settings.json", O_RDONLY) = 5\n'
                f'12 openat(AT_FDCWD, "{root}/scripts/gone.sh", O_RDONLY) = -1 ENOENT (No such file or directory)\n'
                f'12 newfstatat(AT_FDCWD, "{root}/scripts/a.sh", {{st_mode=S_IFREG|0644, st_size=1, ...}}, 0) = 0\n'
                f'13 openat(AT_FDCWD, "/usr/lib/x", O_RDONLY) = 5\n')
            inputs = dotnet_units.traced_inputs(log, root, out, {"scripts/a.sh", "agent/bin/x.dll"},
                                                {"settings.json": "s1"})
            self.assertEqual(set(inputs), {"repo:scripts/a.sh", "dir:scripts", "out:settings.json",
                                           "absent:scripts/gone.sh"})
            script = root / "scripts/a.sh"
            mode = script.stat().st_mode & 0o7777 if os.name == "posix" else 0
            self.assertEqual(inputs["repo:scripts/a.sh"], f"file:v2:{mode:o}:1:{dotnet_units.file_sha(script)}")
            self.assertEqual(inputs["out:settings.json"], "s1")
            self.assertEqual(inputs["absent:scripts/gone.sh"], "missing")


if __name__ == "__main__":
    unittest.main()
