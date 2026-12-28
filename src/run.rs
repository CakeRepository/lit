//! Run the selected test command on exact combined commits and retain the passing revisions.
use crate::args::Args;
use crate::assembly;
use crate::changes::{self, Change};
use crate::files;
use crate::git::Repo;
use crate::json::{self, object, Value};
use crate::merge::{self, Engine, Owners};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
mod components;
use std::process::Command;
use std::time::SystemTime;

type Result<T> = std::result::Result<T, String>;
fn numbers<'a>(items: impl IntoIterator<Item = &'a u64>) -> Value {
    Value::Array(items.into_iter().map(|&n| n.into()).collect())
}
fn note(owners: &mut Owners, paths: impl IntoIterator<Item = Vec<u8>>, change: &Change) {
    let name = change.participant();
    for path in paths {
        owners.entry(path).or_default().insert(name.clone());
    }
}

pub(crate) fn private_dir(prefix: &'static str) -> tempfile::Builder<'static, 'static> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix).rand_bytes(8);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder
}

pub(crate) fn checkout(repo: &Repo, destination: &Path, oid: &str) -> Result<()> {
    let work = Repo::new(destination)?;
    let src = repo
        .path()
        .to_str()
        .ok_or("Non-Unicode repository directory")?;
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let pack = format!(
        "git -c {} -c {} upload-pack",
        quote(&format!("safe.directory={src}")),
        quote(&format!("safe.directory={src}/.git"))
    );
    work.text(
        &[
            "clone",
            "-q",
            "--shared",
            "--no-checkout",
            "--upload-pack",
            &pack,
            src,
            ".",
        ],
        None,
    )?;
    // Git can fall back to a transport clone for a shallow source, ignoring
    // --shared. The assembled commit has no ref, so fetch it explicitly when
    // the clone did not borrow the source's object database.
    if !destination.join(".git/objects/info/alternates").is_file() {
        work.text(
            &[
                "fetch",
                "-q",
                "--no-tags",
                "--no-write-fetch-head",
                "--update-shallow",
                "--upload-pack",
                &pack,
                "origin",
                oid,
            ],
            None,
        )?;
    }
    work.text(&["remote", "remove", "origin"], None)?;
    work.text(&["checkout", "-q", "--detach", oid], None)?;
    Ok(())
}

fn candidate_test(repo: &Repo, directory: &Path, oid: &str, args: &[String]) -> Result<bool> {
    let tmp = private_dir("candidate-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    checkout(repo, tmp.path(), oid)?;
    let path = directory.join(format!("{oid}.log"));
    let log = fs::File::create(&path).map_err(|e| e.to_string())?;
    let out = Command::new(&args[0])
        .args(&args[1..])
        .current_dir(tmp.path())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .status()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("[Errno 2] No such file or directory: '{}'", args[0])
            } else {
                e.to_string()
            }
        })?;
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        out.code().unwrap_or_else(|| -out.signal().unwrap_or(1))
    };
    #[cfg(not(unix))]
    let code = out.code().unwrap_or(2);
    match code {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(format!(
            "Test infrastructure exited {code}. See {}",
            path.display()
        )),
    }
}

struct Batch<'a> {
    engine: Engine<'a>,
    directory: &'a Path,
    test: &'a [String],
    stamp: i64,
    tip: String,
    accepted: BTreeSet<u64>,
    owners: Owners,
    failed: BTreeSet<String>,
    history: Vec<Value>,
}

pub(crate) struct Assembly {
    pub(crate) tip: String,
    pub(crate) members: Vec<u64>,
    owners: Owners,
    pub(crate) entry: Value,
}
pub(crate) fn assemble(
    engine: &mut Engine<'_>,
    base: &str,
    group: &[Change],
    stamp: i64,
    accepted: &BTreeSet<u64>,
    prior_owners: &Owners,
) -> Result<Assembly> {
    let mut ours = base.to_owned();
    let mut owners = prior_owners.clone();
    let mut members = Vec::new();
    let mut pending = Vec::new();
    let mut fixes = Vec::new();
    let mut available = accepted.clone();
    let fast = if group.iter().all(|c| c.requires.is_subset(&available)) {
        assembly::batch(engine.repo, &ours, group, engine.jobs, stamp)?
    } else {
        None
    };
    let kind = if let Some((tip, mut paths)) = fast {
        ours = tip;
        for change in group {
            members.push(change.number);
            note(
                &mut owners,
                paths.remove(&change.head).ok_or("Incomplete change set")?,
                change,
            );
        }
        "disjoint"
    } else {
        for change in group {
            let missing: Vec<_> = change.requires.difference(&available).collect();
            if !missing.is_empty() {
                pending.push(object([
                    ("number", change.number.into()),
                    ("author", change.author.as_str().into()),
                    ("requires", numbers(missing)),
                ]));
                continue;
            }
            let merged = engine.merge(&ours, change, &owners, stamp)?;
            fixes.extend(merged.fixes);
            if let Some(head) = merged.head {
                note(
                    &mut owners,
                    merge::path_changes(engine.repo, &ours, &head)?,
                    change,
                );
                ours = head;
                members.push(change.number);
                available.insert(change.number);
            } else {
                pending.push(object([
                    ("number", change.number.into()),
                    ("author", change.author.as_str().into()),
                    ("conflicts", Value::Array(merged.conflicts)),
                ]));
            }
        }
        "three-way"
    };
    let entry = object([
        ("assembly", kind.into()),
        ("base", base.into()),
        ("candidate", ours.as_str().into()),
        ("members", numbers(&members)),
        ("pending", Value::Array(pending)),
        ("resolved", Value::Array(fixes)),
        ("result", "empty".into()),
    ]);
    Ok(Assembly {
        tip: ours,
        members,
        owners,
        entry,
    })
}

impl Batch<'_> {
    /// Build the first-parent chain one tested edge at a time. A later PR can
    /// make an earlier one pass, so give held changes one more turn on a new
    /// base. Keeping the original order in each pass also respects stacked PRs.
    fn check_prefixes(&mut self, changes: &[Change]) -> Result<()> {
        let mut held = Vec::new();
        for change in changes {
            let index = self.history.len();
            self.attempt(std::slice::from_ref(change))?;
            if !self.accepted.contains(&change.number) {
                held.push((index, change));
            }
        }
        for (index, change) in held {
            let record = &mut self.history[index];
            if record.field("base")?.string()? == self.tip {
                continue;
            }
            // A failed attempt stays in the audit trail. Only the last
            // failure for a change may tell its author to take it back.
            if let Value::Object(row) = record {
                if let Some(reason) = row.remove("returned") {
                    row.insert("deferred".into(), reason);
                }
            }
            self.attempt(std::slice::from_ref(change))?;
        }
        Ok(())
    }

    fn attempt(&mut self, group: &[Change]) -> Result<()> {
        let Assembly {
            tip: ours,
            members,
            owners,
            entry,
        } = assemble(
            &mut self.engine,
            &self.tip,
            group,
            self.stamp,
            &self.accepted,
            &self.owners,
        )?;
        self.history.push(entry);
        let Value::Object(record) = self.history.last_mut().unwrap() else {
            unreachable!()
        };
        if members.is_empty() {
            return Ok(());
        }
        let tree = self
            .engine
            .repo
            .text(&["rev-parse", &format!("{ours}^{{tree}}")], None)?;
        record.insert("tree".into(), Value::String(tree));
        record.insert("result".into(), "interrupted".into());
        let result = if self.failed.contains(&ours) {
            "known-failure"
        } else if candidate_test(self.engine.repo, self.directory, &ours, self.test)? {
            "pass"
        } else {
            self.failed.insert(ours.clone());
            "fail"
        };
        record.insert("result".into(), result.into());
        if result == "pass" {
            self.owners = owners;
            self.tip = ours;
            self.accepted.extend(members);
        } else if group.len() > 1 {
            let (left, right) = group.split_at(group.len() / 2);
            self.attempt(left)?;
            self.attempt(right)?;
        } else {
            let one = &group[0];
            record.insert(
                "returned".into(),
                object([
                    ("number", one.number.into()),
                    ("head", one.head.as_str().into()),
                    ("author", one.author.as_str().into()),
                    ("tested_on", self.tip.as_str().into()),
                ]),
            );
        }
        Ok(())
    }
}

fn shadow(repo: &Repo, snapshot: &Path, args: &Args<'_>, directory: &Path) -> Result<()> {
    let Some(store) = args.optional("--shadow-store") else {
        return Ok(());
    };
    let options = crate::footprint::shadow::Options {
        store: Path::new(store),
        job: args.required("--shadow-job")?,
        proofs: args.optional("--shadow-proofs").map(Path::new),
        discover: args.all("--shadow-discover").to_vec(),
        strip: args.optional("--shadow-strip").unwrap_or(""),
    };
    crate::footprint::shadow::for_run(repo, snapshot, &options, directory)
}

fn argument_error(message: String) -> String {
    crate::args::error("run", include_str!("help/run.txt"), message)
}
fn test_option(arg: &str) -> bool {
    let flag = arg.split('=').next().unwrap_or(arg);
    flag.len() > 2 && "--test".starts_with(flag)
}

fn execute(argv: &[String]) -> Result<i32> {
    let mut options = Vec::new();
    let mut test = None;
    let mut pos = 0;
    while let Some(arg) = argv.get(pos) {
        pos += 1;
        if arg == "--" {
            options.push(arg.clone());
            options.extend_from_slice(&argv[pos..]);
            break;
        }
        if test_option(arg) {
            if let Some((_, inline)) = arg.split_once('=') {
                test = Some(vec![inline.to_owned()]);
            } else {
                test = Some(argv[pos..].to_vec());
                break;
            }
        } else {
            options.push(arg.clone());
        }
    }
    let args = Args::with_options(
        &options,
        &[
            "--repo",
            "--state",
            "--jobs",
            "--shadow-store",
            "--shadow-job",
            "--shadow-proofs",
            "--shadow-strip",
        ],
        &["--components", "--check-prefixes"],
        &["--shadow-discover"],
    )
    .map_err(argument_error)?;
    let job_count = args
        .optional("--jobs")
        .map(|s| {
            s.parse::<i64>()
                .map_err(|_| argument_error(format!("argument --jobs: invalid int value: '{s}'")))
        })
        .transpose()?;
    let mut missing = Vec::new();
    if args.positional.is_empty() {
        missing.push("snapshot");
    }
    if test.is_none() {
        missing.push("--test");
    }
    for flag in ["--state", "--repo"] {
        if !args.has(flag) {
            missing.push(flag);
        }
    }
    if !missing.is_empty() {
        return Err(argument_error(format!(
            "the following arguments are required: {}",
            missing.join(", ")
        )));
    }
    if args.positional.len() > 1 {
        return Err(argument_error(format!(
            "unrecognized arguments: {}",
            args.positional[1..].join(" ")
        )));
    }
    let test = test.unwrap();
    if args.has("--shadow-store") && !args.has("--shadow-job") {
        return Err("--shadow-store needs --shadow-job".into());
    }
    if test.is_empty() {
        return Err("Supply the full suite command after --test".into());
    }
    let snapshot_path = args.positional[0];
    let snapshot_path = Path::new(snapshot_path);
    let raw = files::read(snapshot_path)?;
    let snapshot = json::parse(std::str::from_utf8(&raw).map_err(|e| e.to_string())?)?;
    let repo = Repo::new(Path::new(args.required("--repo")?))?;
    let state = Path::new(args.required("--state")?);
    let jobs = match job_count {
        Some(n) => usize::try_from(n)
            .ok()
            .filter(|&n| n > 0)
            .ok_or("jobs must be positive")?,
        None => std::thread::available_parallelism().map_or(1, |n| n.get().min(8)),
    };
    let base = snapshot.field("base")?.string()?;
    let changes = changes::ordered(&repo, base, snapshot.field("changes")?.array()?)?;
    let stamp = timestamp()?;
    let validation = Validation {
        command: &test,
        check_prefixes: args.has("--check-prefixes"),
    };
    if args.has("--components") {
        let options = crate::footprint::shadow::Options {
            store: Path::new(args.required("--shadow-store")?),
            job: args.required("--shadow-job")?,
            proofs: args.optional("--shadow-proofs").map(Path::new),
            discover: args.all("--shadow-discover").to_vec(),
            strip: args.optional("--shadow-strip").unwrap_or(""),
        };
        let plan = crate::footprint::shadow::report(&repo, &snapshot, &options, None, None)?;
        let groups = components::groups(&changes, plan.field("decision")?)?;
        let mut complete = true;
        for group in groups {
            let members = group.iter().map(|c| c.number).collect();
            let part = components::subset(&snapshot, &members)?;
            let (receipt, all) = test_batch(&repo, state, &part, &group, jobs, stamp, validation)?;
            println!("{}", receipt.display());
            complete &= all;
        }
        return Ok(i32::from(!complete));
    }
    let (receipt, all) = test_batch(&repo, state, &snapshot, &changes, jobs, stamp, validation)?;
    shadow(&repo, snapshot_path, &args, receipt.parent().unwrap())?;
    println!("{}", receipt.display());
    Ok(i32::from(!all))
}

fn timestamp() -> Result<i64> {
    Ok(
        match std::env::var("SOURCE_DATE_EPOCH")
            .ok()
            .filter(|s| !s.is_empty())
        {
            Some(s) => s.parse().map_err(|_| "Invalid SOURCE_DATE_EPOCH")?,
            None => SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_secs() as i64,
        },
    )
}

#[derive(Clone, Copy)]
pub(crate) struct Validation<'a> {
    command: &'a [String],
    check_prefixes: bool,
}

impl<'a> Validation<'a> {
    // Older land --recheck requires "command". Keep a distinct key so an
    // older binary cannot silently revalidate only the tip on a new base.
    fn receipt_field(self) -> (&'static str, Value) {
        let key = if self.check_prefixes {
            "prefix_command"
        } else {
            "command"
        };
        (
            key,
            Value::Array(self.command.iter().cloned().map(Value::String).collect()),
        )
    }

    pub(crate) fn for_recheck(row: &Value, command: &'a [String]) -> Result<Self> {
        let (expected, check_prefixes) = match (row.get("command"), row.get("prefix_command")) {
            (Some(cmd), None) => (cmd, false),
            (None, Some(cmd)) => (cmd, true),
            _ => return Err("Expected exactly one validation command in the receipt".into()),
        };
        let expected = expected.array()?;
        if command.is_empty()
            || expected.len() != command.len()
            || expected
                .iter()
                .zip(command)
                .any(|(v, arg)| v.string().ok() != Some(arg))
        {
            return Err("Supply the same trusted validation command used by run".into());
        }
        Ok(Self {
            command,
            check_prefixes,
        })
    }
}

pub(crate) fn recheck(
    repo: &Repo,
    receipt: &Path,
    live: &Value,
    members: &BTreeSet<u64>,
    validation: Validation<'_>,
) -> Result<PathBuf> {
    let receipt = receipt.canonicalize().map_err(|e| e.to_string())?;
    let runs = receipt
        .parent()
        .and_then(Path::parent)
        .filter(|p| p.ends_with("runs"))
        .ok_or("Expected a receipt in the run state directory")?;
    let state = runs.parent().ok_or("Missing run state directory")?;
    let snapshot = components::subset(live, members)?;
    let changes = changes::ordered(
        repo,
        snapshot.field("base")?.string()?,
        snapshot.field("changes")?.array()?,
    )?;
    let (path, all) = test_batch(
        repo,
        state,
        &snapshot,
        &changes,
        1,
        timestamp()?,
        validation,
    )?;
    if !all || changes.len() != members.len() {
        return Err(format!(
            "Component did not pass on the new base; see {}",
            path.display()
        ));
    }
    Ok(path)
}

fn test_batch(
    repo: &Repo,
    state: &Path,
    snapshot: &Value,
    changes: &[Change],
    jobs: usize,
    stamp: i64,
    validation: Validation<'_>,
) -> Result<(PathBuf, bool)> {
    let base = snapshot.field("base")?.string()?;
    let runs = state.join("runs");
    fs::create_dir_all(&runs).map_err(|e| e.to_string())?;
    let directory = private_dir("batch-")
        .tempdir_in(runs)
        .map_err(|e| e.to_string())?
        .keep();
    let mut batch = Batch {
        engine: Engine {
            repo,
            state,
            jobs,
            hinted: BTreeSet::new(),
        },
        directory: &directory,
        test: validation.command,
        stamp,
        tip: base.into(),
        accepted: BTreeSet::new(),
        failed: BTreeSet::new(),
        owners: BTreeMap::new(),
        history: Vec::new(),
    };
    let tested = if validation.check_prefixes {
        batch.check_prefixes(changes)
    } else {
        batch.attempt(changes)
    };
    merge::write_json(
        &directory.join("attempts.json"),
        &Value::Array(batch.history),
    )?;
    tested?;
    if !batch.accepted.is_empty() {
        let name = directory
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("Missing batch name")?;
        repo.text(
            &[
                "update-ref",
                &format!("refs/concurrent-merge/tested/{name}"),
                &batch.tip,
            ],
            None,
        )?;
    }
    let result = object([
        ("snapshot", snapshot.clone()),
        ("final", Value::String(batch.tip)),
        ("tested", numbers(&batch.accepted)),
        validation.receipt_field(),
    ]);
    merge::write_json(&directory.join("result.json"), &result)?;
    Ok((
        Repo::new(&directory)?.path().join("result.json"),
        batch.accepted.len() == changes.len(),
    ))
}

pub fn command(argv: &[String]) -> i32 {
    if argv
        .iter()
        .take_while(|s| !(test_option(s) && !s.contains('=')))
        .any(|s| matches!(s.as_str(), "-h" | "--help"))
    {
        print!("{}", include_str!("help/run.txt"));
        return 0;
    }
    match execute(argv) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_unreferenced_candidate_from_shallow_source() {
        let source = tempfile::tempdir().unwrap();
        let repo = Repo::new(source.path()).unwrap();
        repo.text(&["init", "-q", "--bare", "-b", "main"], None)
            .unwrap();
        let tree = repo.text(&["mktree"], Some(b"")).unwrap();
        let base = repo
            .text(
                &[
                    "-c",
                    "user.name=Lit",
                    "-c",
                    "user.email=test@localhost",
                    "commit-tree",
                    &tree,
                    "-m",
                    "base",
                ],
                None,
            )
            .unwrap();
        repo.text(&["update-ref", "refs/heads/main", &base], None)
            .unwrap();
        fs::write(source.path().join("shallow"), format!("{base}\n")).unwrap();
        let oid = repo
            .commit(&tree, &base, &base, "candidate", 1700000000)
            .unwrap();
        let dest = tempfile::tempdir().unwrap();
        checkout(&repo, dest.path(), &oid).unwrap();
        let work = Repo::new(dest.path()).unwrap();
        assert_eq!(work.text(&["rev-parse", "HEAD"], None).unwrap(), oid);
        assert_eq!(work.text(&["remote"], None).unwrap(), "");
    }
}
