//! Reconstruct a complete attempt without consulting mutable worker caches.
use super::*;

pub(super) const HELP: &str = include_str!("../../help/check-shards.txt");

fn count(row: &Value, key: &str) -> Result<usize> {
    row.field(key)
        .and_then(Value::number)
        .ok()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| format!("Invalid shard field: {key}"))
}

fn members<'a>(row: &'a Value, key: &str) -> Result<BTreeSet<&'a str>> {
    let invalid = || format!("Invalid shard field: {key}");
    let names = row.field(key).and_then(strings).map_err(|_| invalid())?;
    let set = names.iter().copied().collect::<BTreeSet<_>>();
    if set.len() != names.len() {
        return Err(invalid());
    }
    Ok(set)
}

struct Coverage<'a> {
    ran: BTreeSet<&'a str>,
    skipped: BTreeSet<&'a str>,
    failed: BTreeSet<&'a str>,
    unsound: BTreeSet<&'a str>,
}

fn coverage<'a>(row: &'a Value, expected: &BTreeSet<&str>, mode: &str) -> Result<Coverage<'a>> {
    let failed = members(row, "failed")?;
    let unsound = members(row, "unsound")?;
    let reads = row.field("failed_reads")?.object()?;
    if count(row, "exit_code")? != usize::from(!failed.is_empty())
        || reads.len() != failed.len()
        || !failed.iter().all(|name| reads.contains_key(*name))
    {
        return Err("Inconsistent shard failure evidence".into());
    }
    let ran = members(row, "shard_executed")?;
    let skipped = members(row, "shard_skipped")?;
    let batch = row.field("batch")?;
    if !matches!(batch, Value::Null) {
        if mode != "enforce" || ran.is_empty() || count(batch, "files")? != ran.len() {
            return Err("Inconsistent shard batch".into());
        }
        let code = match batch.field("exit_code")? {
            Value::Number(s) => s.parse::<i32>().ok(),
            _ => None,
        }
        .ok_or("Invalid shard batch exit code")?;
        let traced = count(batch, "traced")?;
        if batch.field("traced_after")?.boolean()? != (traced > 0)
            || traced < failed.len()
            || traced > ran.len()
            || (code == 0) != (traced == 0)
        {
            return Err("Inconsistent shard batch retry".into());
        }
    }
    let reusable = members(row, "reusable")?;
    let decisions = row.field("decisions")?.object()?;
    if count(row, "units")? != expected.len()
        || count(row, "predicted_reusable")? != reusable.len()
        || reusable.len() + decisions.len() != expected.len()
        || !reusable.is_subset(expected)
        || decisions
            .keys()
            .any(|n| !expected.contains(n.as_str()) || reusable.contains(n.as_str()))
    {
        return Err("Shard test list differs from the expected suite".into());
    }
    let audited = count(row, "audited")?;
    let reused = count(row, "reused")?;
    if !ran.is_disjoint(&skipped)
        || !skipped.is_subset(&reusable)
        || count(row, "ran")? != ran.len()
        || count(row, "shard_reused")? != skipped.len()
        || skipped.len() > reused
        || audited > reusable.len()
        || (mode == "shadow" && reused != 0)
        || (mode == "enforce"
            && (reused != reusable.len() - audited
                || ran.intersection(&reusable).count() > audited))
    {
        return Err("Inconsistent shard execution or reuse".into());
    }
    if !failed.is_subset(&ran) || !failed.intersection(&reusable).eq(unsound.iter()) {
        return Err("Inconsistent shard failure evidence".into());
    }
    Ok(Coverage {
        ran,
        skipped,
        failed,
        unsound,
    })
}

fn worker(row: &Value, shards: usize) -> Result<usize> {
    let part = row.field("shard")?.string()?;
    let i = part
        .split_once('/')
        .and_then(|(n, _)| n.parse::<usize>().ok())
        .filter(|&n| n > 0 && part == format!("{n}/{shards}"))
        .ok_or("Invalid shard number")?;
    Ok(i - 1)
}

pub(super) fn run(argv: &[String]) -> Result<i32> {
    let err = |s| args::error("check-shards", HELP, s);
    let args = Args::with_options(
        argv,
        &[
            "--shard-run",
            "--job",
            "--commit",
            "--mode",
            "--shards",
            "--units-file",
            "--pin-file",
        ],
        &["--report-failures"],
        &[],
    )
    .map_err(err)?;
    let run = args.required("--shard-run").map_err(err)?;
    let job = args.required("--job").map_err(err)?;
    let commit = args.required("--commit").map_err(err)?;
    let mode = args.required("--mode").map_err(err)?;
    shards::validate_run(run, mode)?;
    job_dir(Path::new("."), job)?;
    if !crate::snapshot::valid_oid(commit) {
        return Err("Expected a full commit ID".into());
    }
    let shards = args
        .required("--shards")
        .map_err(err)?
        .parse::<usize>()
        .unwrap_or(0);
    let units = sort_names(trace_cli::lines(
        args.required("--units-file").map_err(err)?,
    )?);
    let expected = units.iter().map(String::as_str).collect::<BTreeSet<_>>();
    if units.is_empty() || units.len() != expected.len() || shards == 0 {
        return Err("Expected a nonempty distinct test list and a positive shard count".into());
    }
    let pinned = args
        .optional("--pin-file")
        .map(trace_cli::lines)
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .collect::<BTreeSet<_>>();
    let mut workers = BTreeSet::new();
    let mut owners = BTreeMap::new();
    let mut plan = None;
    let mut ran = 0;
    let mut failed = BTreeSet::new();
    let mut unsound = BTreeSet::new();
    for path in &args.positional {
        let row = paths::read(Path::new(path))?;
        if [
            ("shard_run", run),
            ("job", job),
            ("commit", commit),
            ("mode", mode),
        ]
        .iter()
        .any(|&(key, want)| row.get(key).and_then(|v| v.string().ok()) != Some(want))
        {
            return Err("Shard receipt does not match the expected attempt".into());
        }
        let i = worker(&row, shards)?;
        if i >= shards || !workers.insert(i) {
            return Err("Invalid or duplicate shard".into());
        }
        let hash = row
            .get("shard_plan")
            .and_then(|v| v.string().ok())
            .ok_or("Missing or conflicting shard plans")?;
        if plan.get_or_insert_with(|| hash.to_owned()) != hash {
            return Err("Missing or conflicting shard plans".into());
        }
        let group = coverage(&row, &expected, mode)?;
        ran += group.ran.len();
        failed.extend(group.failed.into_iter().map(str::to_owned));
        unsound.extend(group.unsound.into_iter().map(str::to_owned));
        for name in group.ran.union(&group.skipped) {
            if !expected.contains(name)
                || (i != 0 && pinned.contains(*name))
                || owners.insert((*name).to_owned(), i).is_some()
            {
                return Err("Unexpected, duplicate or misplaced test".into());
            }
        }
    }
    if workers.len() != shards || owners.len() != units.len() {
        return Err("Incomplete shard coverage".into());
    }
    let key = shards::key(job, commit, mode, shards, &units, &pinned);
    let order = Value::Array(units.iter().map(|n| (owners[n] as u64).into()).collect());
    let hash = shards::fingerprint(&key, &order);
    if plan.as_ref() != Some(&hash) {
        return Err("Shard ownership does not match the plan".into());
    }
    // A partial attempt cannot supply retry names. Wait for every worker
    // and verify ownership before emitting any failure report.
    let mut summary = Map::from([
        ("job".into(), job.into()),
        ("commit".into(), commit.into()),
        ("mode".into(), mode.into()),
        ("shard_run".into(), run.into()),
        ("shard_plan".into(), Value::String(hash)),
        ("shards".into(), (shards as u64).into()),
        ("units".into(), (units.len() as u64).into()),
        ("ran".into(), (ran as u64).into()),
        ("reused".into(), ((units.len() - ran) as u64).into()),
    ]);
    let code = if failed.is_empty() {
        0
    } else if args.has("--report-failures") {
        summary.insert("exit_code".into(), 1u64.into());
        summary.insert("failed".into(), names(&failed));
        summary.insert("unsound".into(), names(&unsound));
        1
    } else {
        return Err("Shard reported a failure or incomplete verdict".into());
    };
    println!("{}", paths::sorted(&Value::Object(summary), true));
    Ok(code)
}
