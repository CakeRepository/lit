"""Run a .NET test project's classes against a store of each class's last passing program map.

`dotnet test` reads every assembly the tests load, so a file-level trace of it says only "everything". The program
map (dotnet/Program.cs) looks inside the assemblies instead: for each test class it walks the IL of every method
the class can reach across the repository's own projects and hashes it. A class whose hash, external packages,
runtime, test command and data files all match its last passing record is eligible for reuse.

The map is conservative (see Program.cs): virtual calls count every override of a created type, types named as
data count whole, string lookups of types make the class depend on the whole program. What it cannot see is data:
files the tests read at run time. So main's runs (refresh, sweep) run each class it records alone, under strace,
and keep exactly what that process opened, listed or looked for in the repository and the output folder: a
class reruns when one of its own files changes, a directory it listed gains or loses an entry, or a path it found
missing appears. Untracked files outside bin/ and obj/ are not inputs.

Modes, as cached-units: enforce runs the classes whose inputs changed, classes with no record, and an audit sample,
in one `dotnet test --filter` process, and writes no record (merge groups and pull requests). refresh runs the
same set on main, one class per process, and records each class that passed. sweep does that for every class.
plan runs nothing.
"""

from __future__ import annotations

from datetime import datetime, timezone
from hashlib import sha256
import json
import os
from pathlib import Path
import random
import re
import shlex
import stat
import subprocess
import tempfile
import time
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from itertools import islice

from .cache import validate_audit_rate
from .engine import write_json

MODES = ("enforce", "refresh", "sweep", "plan")
TOOL_DIR = Path(__file__).resolve().parent / "dotnet"
RECORD_VERSION = 6  # Earlier records can resolve relative reads against the wrong directory.
TRACE_CALLS = "open,openat,openat2,creat,stat,lstat,newfstatat,statx,access,faccessat,faccessat2,readlink,readlinkat"
TRACE_START = re.compile(r"^\d+\s+(" + TRACE_CALLS.replace(",", "|") + r")\(")
TRACE_LINE = re.compile(
    TRACE_START.pattern + r'(?:(AT_FDCWD|-?\d+)(?:<([^>]*)>)?, )?"((?:[^"\\]|\\.)*)".*\)\s+=\s+(-?\d+.*|\?(?:\s+.*)?)$')


def file_sha(path):
    h = sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def text_sha(text):
    return sha256(text.encode("utf8")).hexdigest()


def tool(store, log):
    """Build the program map tool once per version of its source, inside the store."""
    source = sorted(p for p in TOOL_DIR.iterdir() if p.suffix in (".cs", ".csproj"))
    version = text_sha("".join(p.name + file_sha(p) for p in source))[:16]
    out = Path(store) / "tools" / f"litilmap-{version}"
    dll = out / "LitIlMap.dll"
    if not dll.exists():
        with tempfile.TemporaryDirectory(prefix="litilmap-") as scratch:
            for p in source:
                (Path(scratch) / p.name).write_bytes(p.read_bytes())
            built = subprocess.run(
                ["dotnet", "build", scratch, "-c", "Release", "-o", str(out), "-v", "q", "-nologo"],
                capture_output=True, text=True,
            )
            if log:
                log.write(built.stdout + built.stderr)
            if built.returncode != 0 or not dll.exists():
                raise RuntimeError("Could not build the .NET program map tool:\n" + built.stdout[-4000:])
    return dll


def own_assemblies(output_dir, tests_dll):
    """The repository's own projects in a test output folder, from the test project's deps.json."""
    deps = Path(output_dir) / (Path(tests_dll).stem + ".deps.json")
    data = json.loads(deps.read_text(encoding="utf8"))
    names = [k.split("/")[0] for k, v in data.get("libraries", {}).items() if v.get("type") == "project"]
    found = [str(Path(output_dir) / f"{n}.dll") for n in names if (Path(output_dir) / f"{n}.dll").exists()]
    packages = sorted(k for k, v in data.get("libraries", {}).items() if v.get("type") != "project")
    return found, packages


def _entry_kind(path):
    mode = path.lstat().st_mode
    if stat.S_ISLNK(mode):
        return "l"
    if stat.S_ISDIR(mode):
        return "d"
    if stat.S_ISREG(mode):
        return "f"
    raise ValueError(f"Unsupported .NET directory entry: {path}")


def _listing(entries):
    # Names can contain newlines. Earlier output listings conflated links
    # with files, and repository listings did not record kinds at all.
    return "dir:v2:" + text_sha("\0".join(sorted(entries)))


def output_inputs(output_dir, own, tests_dll):
    """Snapshot the output tree once, before workers run. Only observed content enters a class record."""
    skip = {Path(p).name for p in own} | {Path(p).stem + ".pdb" for p in own} | {Path(tests_dll).stem + ".deps.json"}
    external, content = {}, {}
    base = Path(output_dir)

    def visit(directory):
        entries = []
        for p in directory.iterdir():
            rel = p.relative_to(base).as_posix()
            kind = _entry_kind(p)
            entries.append(kind + p.name)
            if kind == "d":
                visit(p)
                continue
            # Absence still matters for files whose bytes are accounted for elsewhere or ignored.
            content[rel] = "present"
            if not p.is_file() or p.name in skip or p.suffix == ".pdb":
                continue
            if (p.suffix in (".dll", ".so", ".dylib", ".exe") or (rel.startswith("runtimes/") and p.suffix != ".xml")
                    or p.name.endswith(".json") and ".runtimeconfig." in p.name):
                external[rel] = file_sha(p)
            else:
                content[rel] = file_sha(p)
        rel = directory.relative_to(base).as_posix() if directory != base else ""
        content[rel] = _listing(entries)

    visit(base)
    return external, content


def run_map(dll, tests_dll, own, names, out_path):
    argv = ["dotnet", str(dll), "--tests", str(tests_dll), "--out", str(out_path)]
    for o in own:
        argv += ["--own", o]
    for n in sorted(set(names)):
        argv += ["--content", n]
    done = subprocess.run(argv, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError("The .NET program map failed:\n" + done.stderr[-4000:])
    return json.loads(Path(out_path).read_text(encoding="utf8"))


def runtime_identity():
    try:
        sdk = subprocess.run(["dotnet", "--version"], capture_output=True, text=True).stdout.strip()
        runtimes = subprocess.run(["dotnet", "--list-runtimes"], capture_output=True, text=True).stdout.strip()
    except OSError:
        sdk, runtimes = "?", "?"
    return text_sha(f"{sdk}\n{runtimes}\n{os.uname().machine}")


def class_filter(names):
    # A class's tests are named "<class>.<method>"; the trailing dot keeps Foo from selecting FooBar.
    return "|".join(f"FullyQualifiedName~{n}." for n in sorted(names))


def _trace_calls(lines):
    """Reconstruct strace -f calls before interpreting paths and return values."""
    pending = {}
    observed = False
    for line in lines:
        resumed = False
        if line.endswith("<unfinished ...>") or "resumed>" in line:
            fields = line.split(None, 1)
            if len(fields) != 2 or not fields[0].isdigit():
                raise ValueError("Invalid .NET trace thread")
            tid, body = fields
            if line.endswith("<unfinished ...>"):
                if tid in pending:
                    raise ValueError("Overlapping .NET trace calls on the same thread")
                pending[tid] = line.removesuffix("<unfinished ...>")
                continue
            if body.startswith("<... "):
                start = pending.pop(tid, None)
                name, separator, tail = body[5:].partition(" resumed>")
                if not start or not separator or start.split(None, 1)[1].partition("(")[0] != name:
                    raise ValueError("Unmatched .NET trace resumption")
                line = start + tail
                resumed = True
        m = TRACE_LINE.match(line)
        if not m:
            if resumed:
                raise ValueError("Incomplete resumed .NET trace call")
            if '"' in line and TRACE_START.match(line):
                raise ValueError("Invalid .NET trace path")
            continue
        call, fd, base, raw, result = m.groups()
        # AT_EMPTY_PATH does not name the directory itself.
        if not raw:
            continue
        path = Path(_unquote(raw))
        if not path.is_absolute():
            if base is not None:
                directory = Path(_unquote(base))
                if not directory.is_absolute():
                    raise ValueError("Invalid .NET trace directory")
                path = directory / path
            elif fd:
                raise ValueError("Unresolved .NET trace directory descriptor")
        observed = True
        yield call, path, result
    if pending or not observed:
        raise ValueError("Incomplete or empty .NET trace")


def _unquote(raw):
    """Decode strace's C escapes for both the directory and its relative name."""
    try:
        return raw.encode("latin1").decode("unicode_escape").encode("latin1").decode("utf8")
    except (UnicodeError, ValueError):
        return raw


def traced_inputs(trace_path, workdir, output_dir, tracked, content):
    """What one test process read, as {key: digest}, from an strace log of file syscalls.

    repo:<path>  a tracked file it opened, by content hash and metadata
    dir:<path>   a tracked directory it opened (to list it), by the hash of its tracked entries
    out:<path>   output data, file presence or immediate directory entries
    out-absent:<path>  an output path it looked for but did not find
    stat:<path>  a repository path it only looked at (exists, stat, readlink), by metadata
    absent:<path> a repository path it tried to open that did not exist

    Paths in bin/ and obj/ are build output, which the program map and the output folder hashes already cover.
    Prefer the directory strace observed for this call. Only names without directory information
    use the usual output folder and repository root fallback."""
    found = {}
    root = Path(workdir).resolve()
    out = Path(output_dir).resolve()
    dirs = {""}
    for t in tracked:
        parts = t.split("/")
        for i in range(1, len(parts)):
            dirs.add("/".join(parts[:i]))
    lines = Path(trace_path).read_text(encoding="utf8", errors="replace").splitlines()
    for call, path, result in _trace_calls(lines):
        failed = result.startswith("-1")
        missing = failed and ("ENOENT" in result or "ENOTDIR" in result)
        if not path.is_absolute():
            candidate = Path(os.path.normpath(out / path))
            # A miss cannot tell us which of the two usual working directories was used.
            if missing and candidate.is_relative_to(out):
                rel = "" if candidate == out else candidate.relative_to(out).as_posix()
                found["out-absent:" + rel] = "missing"
            path = candidate if not missing and candidate.exists() else root / path
        path = Path(os.path.normpath(path))
        # A worker can exit during a syscall. A complete "= ?" line still
        # identifies the path. Keep the possible read, including an absence.
        interrupted = result.startswith("?")
        try:
            rel_out = path.relative_to(out).as_posix()
        except ValueError:
            rel_out = None
        if rel_out is not None:
            rel_out = "" if rel_out == "." else rel_out
            if missing:
                found["out-absent:" + rel_out] = "missing"
            elif not failed and rel_out in content:
                found["out:" + rel_out] = content[rel_out]
            elif interrupted and rel_out:
                found["out:" + rel_out] = "missing"
            continue
        try:
            rel = path.relative_to(root).as_posix()
        except ValueError:
            continue
        rel = "" if rel == "." else rel
        if "/bin/" in f"/{rel}/" or "/obj/" in f"/{rel}/" or rel == ".git" or rel.startswith(".git/"):
            continue
        opened = call in ("open", "openat", "openat2", "creat")
        if failed:
            if missing:
                found.setdefault("absent:" + rel, "missing")
            elif rel in tracked and ("EACCES" in result or (
                    call in ("readlink", "readlinkat") and "EINVAL" in result)):
                # LinkTarget == null on a regular file is a real observation.
                found.setdefault("stat:" + rel, "seen")
        elif opened and rel in tracked:
            found["repo:" + rel] = "file"
        elif opened and rel in dirs:
            found["dir:" + rel] = "dir"
        elif rel in tracked or rel in dirs:
            found.setdefault("stat:" + rel, "seen")
        elif interrupted:
            found.setdefault("absent:" + rel, "missing")
    for key in [k for k in found if k.startswith("stat:")]:
        rel = key[5:]
        if "repo:" + rel in found or "dir:" + rel in found:
            del found[key]  # what it opened says more than that it looked
    return {k: current_digest(k, root, tracked, content) if v in ("file", "dir", "seen") else v
            for k, v in found.items()}


def _repository_file(path, opened):
    """An open subsumes a stat only if the record also covers the file's metadata."""
    try:
        info = path.lstat()
    except (FileNotFoundError, NotADirectoryError):
        return "missing"
    prefix = ""
    if stat.S_ISLNK(info.st_mode):
        # readlink sees the literal target even if it is dangling or resolves to the same file.
        prefix = "link:v1:" + sha256(os.fsencode(os.readlink(path))).hexdigest() + ":"
        try:
            info = path.stat()
        except (FileNotFoundError, NotADirectoryError):
            return prefix + "missing"
    if stat.S_ISDIR(info.st_mode):
        return prefix + "dir"
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"Unsupported .NET file input: {path}")
    mode = stat.S_IMODE(info.st_mode) if os.name == "posix" else 0
    signature = f"{prefix}file:v2:{mode:o}:{info.st_size}"
    return signature + ":" + file_sha(path) if opened else signature


def current_digest(key, workdir, tracked, content):
    """What a recorded input is now, in the same terms the record wrote it."""
    kind, _, rel = key.partition(":")
    if kind == "out-absent":
        return "present" if rel in content else "missing"
    if kind == "out":
        return content.get(rel, "missing")
    p = Path(workdir) / rel
    if kind in ("repo", "stat"):
        return _repository_file(p, kind == "repo")
    if kind == "dir":
        if not p.is_dir():
            return "missing"
        prefix = f"{rel}/" if rel else ""
        names = {t[len(prefix):].split("/", 1)[0] for t in tracked if t.startswith(prefix)}
        # GetFiles can see a child change kind without opening it. Limit the
        # comparison to tracked names, as before, but inspect the actual checkout.
        return _listing(_entry_kind(child) + child.name for child in p.iterdir() if child.name in names)
    if kind == "absent":
        return "present" if p.exists() or p.is_symlink() else "missing"
    return "unknown"


def tracked_files(workdir):
    # Text mode normalizes carriage returns, which are legal in Git paths.
    out = subprocess.run(["git", "-C", str(workdir), "ls-files", "-z"], capture_output=True, check=True).stdout
    return {p for p in out.decode("utf-8").split("\0") if p}


def run_tests(template, names, everything, cwd, log, trace=None):
    argv = []
    for part in template:
        if part == "{filter}":
            if not everything:
                argv += ["--filter", class_filter(names)]
        else:
            argv.append(part)
    if trace:
        argv = ["strace", "-f", "-qq", "-y", "--seccomp-bpf", "-e", "trace=" + TRACE_CALLS, "-o", str(trace)] + argv
    started = time.monotonic()
    if log:
        log.write("$ " + shlex.join(argv) + "\n")
        log.flush()
    done = subprocess.run(argv, cwd=cwd, stdout=log or None, stderr=subprocess.STDOUT if log else None)
    return done.returncode, round(time.monotonic() - started, 1)


def record_classes(template, names, workdir, output_dir, tracked, content, log, jobs, done=None, slowest=()):
    """Run each class alone under strace, so what each process read is exactly that class's data inputs.
    done(name, exit code, inputs, seconds) is called as each class finishes; slowest (names) start first.
    Returns the seconds the whole recording took."""
    started = time.monotonic()
    first = {n: i for i, n in enumerate(slowest)}
    order = sorted(names, key=lambda n: (first.get(n, len(first)), n))

    def one(name):
        with tempfile.TemporaryDirectory(prefix="lit-dotnet-class-") as scratch:
            own_log = Path(scratch) / "run.log"
            with open(own_log, "w", encoding="utf8") as handle:
                code, seconds = run_tests(template, [name], False, workdir, handle, Path(scratch) / "strace.log")
            inputs = traced_inputs(Path(scratch) / "strace.log", workdir, output_dir, tracked, content) if code == 0 else {}
            text = own_log.read_text(encoding="utf8", errors="replace")
        return name, code, inputs, seconds, text

    # A test failure is a result. A recorder error aborts the run. Leave
    # unstarted classes outside the executor so shutdown only joins active work.
    width = max(1, min(jobs, len(order)))
    waiting = iter(order)
    with ThreadPoolExecutor(max_workers=width) as pool:
        pending = {pool.submit(one, n) for n in islice(waiting, width)}
        while pending:
            ready, pending = wait(pending, return_when=FIRST_COMPLETED)
            for future in ready:
                name, code, inputs, seconds, text = future.result()
                if log:
                    log.write(f"--- {name}: exit {code} in {seconds}s, {len(inputs)} data inputs\n")
                    if code != 0:
                        log.write(text[-20000:])
                    log.flush()
                if done:
                    done(name, code, inputs, seconds)
            pending.update(pool.submit(one, n) for n in islice(waiting, len(ready)))
    return round(time.monotonic() - started, 1)


def _read_record(path):
    # Bind the exact bytes we parsed, even if the path is replaced during the run.
    try:
        raw = path.read_bytes()
        record = json.loads(raw.decode("utf8"))
        if isinstance(record, dict) and record.get("version") == RECORD_VERSION:
            return record, sha256(raw).hexdigest()
    except (OSError, ValueError):
        pass
    return {}, None


def _decisions(record, mapped, globals_key, now_types, moved_inputs):
    old = record.get("classes", {}) if record.get("globals") == globals_key else {}
    old_types = record.get("types", {})
    changed_types = {t for t, h in now_types.items() if old_types.get(t) != h}
    decisions = {}
    for name, unit in mapped["units"].items():
        prior = old.get(name)
        if prior is None:
            reason = dict(kind="globals" if record.get("classes", {}).get(name) else "new")
        elif prior["key"] != unit["key"]:
            reached = [mapped["type_names"][i] for i in unit["types"]]
            reason = dict(kind="code", types=sorted(t for t in reached if t in changed_types)[:5])
        else:
            moved = moved_inputs(prior.get("files", {}))
            reason = dict(kind="files", files=sorted(moved)[:5]) if moved else dict(kind="reusable")
        decisions[name] = reason
    return old, decisions


def run_dotnet_units(store, job, workdir, tests_dll, template, *, mode="enforce", audit_rate=0.0, log=None,
                     receipt=None, listing=None, rng=None, jobs=None, preserve_audits_from=None):
    if mode not in MODES:
        raise ValueError("mode is enforce, refresh, sweep or plan")
    # Use the same argument vector for the cache key and every worker.
    template = tuple(os.fsdecode(part) for part in template)
    if "{filter}" not in template:
        raise ValueError("The test command needs {filter} where lit puts --filter and the classes to run")
    if preserve_audits_from is not None:
        if mode != "enforce" or not 0 < audit_rate <= 1:
            raise ValueError("--preserve-audits-from requires enforce mode and 0 < --audit-rate <= 1")
        if rng is not None:
            raise ValueError("--preserve-audits-from requires commit-seeded sampling")
    validate_audit_rate(audit_rate)
    workdir = Path(workdir).resolve()
    tests_dll = Path(tests_dll).resolve()
    output_dir = tests_dll.parent
    jobs = jobs or max(1, (os.cpu_count() or 2) // 2)
    commit = subprocess.run(["git", "-C", str(workdir), "rev-parse", "HEAD"], capture_output=True, text=True,
                            check=True).stdout.strip()
    rng = rng or random.Random(commit).random
    started = datetime.now(timezone.utc)
    directory = Path(store) / job
    record_path = directory / "dotnet-record.json"
    record, record_digest = _read_record(record_path)
    if preserve_audits_from is not None:
        previous, parent_digest = _read_record(Path(preserve_audits_from))
        if not parent_digest or record.get("audit_parent") != dict(job=job, sha256=parent_digest):
            raise ValueError("Expected the exact previous .NET record for this job")

    dll = tool(store, log)
    own, packages = own_assemblies(output_dir, tests_dll)
    external, content = output_inputs(output_dir, own, tests_dll)
    with tempfile.TemporaryDirectory(prefix="lit-dotnet-") as scratch:
        mapped = run_map(dll, tests_dll, own, [], Path(scratch) / "map.json")
    units = mapped["units"]
    tracked = tracked_files(workdir)
    globals_key = text_sha(json.dumps(dict(command=template, packages=packages, external=external,
                                           runtime=runtime_identity()), sort_keys=True))

    now_types = dict(zip(mapped["type_names"], mapped["type_hashes"]))
    now_inputs = {}

    def moved_inputs(files):
        moved = []
        for key, digest in files.items():
            if key not in now_inputs:
                now_inputs[key] = current_digest(key, workdir, tracked, content)
            if now_inputs[key] != digest:
                moved.append(key)
        return moved

    old, decisions = _decisions(record, mapped, globals_key, now_types, moved_inputs)
    reusable = [n for n, d in decisions.items() if d["kind"] == "reusable"]
    audited = {n for n in reusable if rng() < audit_rate} if mode in ("enforce", "refresh") else set()
    if preserve_audits_from is not None:
        # Replay the previous sample from draw zero. A withdrawn audit is already mandatory.
        _, earlier = _decisions(previous, mapped, globals_key, now_types, moved_inputs)
        # Every newly covered class needs a passing entry from this refresh.
        # A carried-over entry cannot change eligibility on an identical build.
        producer = record.get("commit")
        gained = sorted(n for n in reusable if earlier[n]["kind"] != "reusable")
        if (not isinstance(producer, str) or not re.fullmatch(r"[a-f0-9]{40}(?:[a-f0-9]{24})?", producer)
                or any(old[n].get("commit") != producer for n in gained)):
            raise ValueError("Newly reusable .NET classes must come from the current record's commit")
        draw = random.Random(commit).random
        prior_audits = {n for n, d in earlier.items() if d["kind"] == "reusable" and draw() < audit_rate}
        handoff = dict(previous_sha256=parent_digest, current_sha256=record_digest,
                       producer_commit=producer, newly_reusable=gained,
                       previous_audits=sorted(prior_audits), current_audits=sorted(audited))
        audited.update(prior_audits.intersection(reusable))
    if mode == "sweep":
        to_run = sorted(units)
    elif mode == "plan":
        to_run, audited = [], set()
    else:
        to_run = sorted(n for n, d in decisions.items() if d["kind"] != "reusable" or n in audited)

    exit_code, seconds = 0, 0.0
    recording = mode in ("refresh", "sweep")
    recorded, failed = [], []
    if to_run and not recording:
        exit_code, seconds = run_tests(template, to_run, len(to_run) == len(units), workdir, log)
    elif to_run:
        classes = {n: e for n, e in old.items() if n in units and n not in to_run and e["key"] == units[n]["key"]}

        def save(final=False):
            # Checkpoints must never advertise a completed handoff.
            link = dict(audit_parent=dict(job=job, sha256=record_digest)) if final and record_digest else {}
            write_json(record_path, dict(version=RECORD_VERSION, commit=commit, globals=globals_key,
                                         classes=classes, types=now_types, **link))

        def done(name, code, inputs, took):
            nonlocal exit_code
            if code == 0:
                classes[name] = dict(key=units[name]["key"], files=inputs, commit=commit, seconds=took)
                recorded.append(name)
            else:
                failed.append(name)
                exit_code = exit_code or code
            if len(recorded) % 10 == 0:
                save()  # a run cut short keeps what it recorded

        prior_seconds = {n: e.get("seconds", 0) for n, e in record.get("classes", {}).items()}
        slowest = sorted(prior_seconds, key=lambda n: -prior_seconds[n])
        # A worker can fail and the run can stop before the first checkpoint.
        # Withdraw the selected passes before any worker starts.
        if any(n in prior_seconds for n in to_run):
            save()
        seconds = record_classes(template, to_run, workdir, output_dir, tracked, content, log, jobs, done, slowest)
        save(final=True)

    reasons = {}
    for d in decisions.values():
        reasons[d["kind"]] = reasons.get(d["kind"], 0) + 1
    row = dict(
        job=job, mode=mode, commit=commit, started=started.isoformat(),
        units=len(units), predicted_reusable=len(reusable),
        ran=len(to_run), reused=len(units) - len(to_run), audited=len(audited),
        exit_code=exit_code, seconds_ran=seconds, reasons=reasons,
        run=sorted(to_run)[:200],
        why={n: decisions[n] for n in sorted(to_run)[:50] if decisions[n]["kind"] != "reusable"},
        dynamic=sorted(n for n, u in units.items() if u.get("dynamic")),
        recorded=len(recorded), failed=sorted(failed),
    )
    if preserve_audits_from is not None:
        row["audit_handoff"] = handoff
    if receipt:
        write_json(Path(receipt), row)
    if listing:
        Path(listing).write_text("".join(n + "\n" for n in to_run), encoding="utf8")
    return row
