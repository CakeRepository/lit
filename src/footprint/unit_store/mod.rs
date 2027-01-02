//! Keep one passing footprint per unit across local and signed proof stores.
mod audit;
mod check;
mod plan;
mod shards;
use super::{
    cache,
    compare::{self, strings},
    digests,
    glob::Pattern,
    names,
    record::{Recording, UnitSource, RUN_ENV},
    symbols, trace_cli, unit_manifest,
    workspace::{self, save, Workspace},
    Result,
};
use crate::{
    args::{self, Args},
    cache_report::Seconds,
    files,
    git::Repo,
    invocation,
    json::{object, Value},
    json_paths as paths,
    store::job_dir,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};
type Map = BTreeMap<String, Value>;
const HELP: &str = include_str!("../../help/cached-units.txt");

fn number(v: &Value) -> Result<f64> {
    if let Value::Number(n) = v {
        n.parse().map_err(|_| "Invalid footprint duration".into())
    } else {
        Err("Invalid footprint duration".into())
    }
}
struct Settings {
    root: PathBuf,
    store: PathBuf,
    job: String,
    template: Vec<String>,
    batch: Option<Vec<String>>,
    batch_report: Option<String>,
    cwd: String,
    mode: String,
    allow_names: Option<Vec<String>>,
    discover: Vec<Pattern>,
    strip: String,
    ignore: Vec<String>,
    scratch: Vec<String>,
    symbols: Vec<Pattern>,
    proofs: Vec<PathBuf>,
    audit_book: Option<PathBuf>,
    log: Option<PathBuf>,
    host: bool,
    network: bool,
    names_mode: bool,
    audit_rate: f64,
    shard: usize,
    shards: usize,
    shard_run: Option<String>,
    partition: Option<shards::Partition>,
    pinned: BTreeSet<String>,
    affected_by: Option<String>,
}
fn marked(s: &str) -> String {
    paths::path_key(s.as_bytes())
}
impl Settings {
    fn parse(a: &Args) -> Result<Self> {
        let err = |s| args::error("cached-units", HELP, s);
        let job = a.required("--job").map_err(err)?.into();
        let store = PathBuf::from(a.required("--store").map_err(err)?);
        let template = trace_cli::template(&marked(a.required("--each").map_err(err)?))?;
        let allow_names = a
            .optional("--units-file")
            .map(trace_cli::lines)
            .transpose()?;
        if allow_names.is_none() && !a.has("--discover") {
            return Err("Give --units-file or --discover".into());
        }
        if !template.iter().any(|s| s.contains("{}")) {
            return Err("The unit command needs {} where the unit name goes".into());
        }
        let spec = |flag: &str, value: &str| -> Result<(usize, usize)> {
            let (i, n) = value
                .split_once('/')
                .and_then(|(i, n)| Some((i.parse::<i64>().ok()?, n.parse::<i64>().ok()?)))
                .ok_or_else(|| err(format!("argument {flag}: use I/N, for example 2/4")))?;
            if i < 1 || i > n {
                return Err(err(format!("argument {flag}: I must be between 1 and N")));
            }
            Ok((i as usize, n as usize))
        };
        let (i, n) = spec("--shard", a.optional("--shard").unwrap_or("1/1"))?;
        let partition = match (a.optional("--partition"), a.optional("--partition-file")) {
            (None, None) => None,
            (Some(value), Some(file)) => {
                let (index, count) = spec("--partition", value)?;
                Some(shards::Partition {
                    index,
                    count,
                    file: file.into(),
                })
            }
            _ => return Err("Give --partition and --partition-file together".into()),
        };
        let mut ignore = Vec::new();
        if !a.has("--strict-env") {
            ignore.extend(RUN_ENV.iter().map(|s| (*s).into()));
        }
        ignore.extend(a.all("--ignore-env").iter().map(|s| marked(s)));
        let batch = a
            .optional("--batch")
            .filter(|s| !s.is_empty())
            .map(|s| trace_cli::template(&marked(s)))
            .transpose()?;
        let mode = a.optional("--mode").unwrap_or("shadow");
        if partition.is_some() && !matches!(mode, "shadow" | "enforce") {
            return Err("Partitions require shadow or enforce mode".into());
        }
        if let Some(run) = a.optional("--shard-run") {
            shards::validate_run(run, mode)?;
        }
        if (a.has("--shard-run") || partition.is_some())
            && batch
                .as_ref()
                .is_some_and(|parts| !parts.iter().any(|p| p.contains("{}")))
        {
            return Err("A shard run needs {} in the batch command".into());
        }
        if !matches!(mode, "shadow" | "enforce" | "plan") {
            return Err(err(format!("argument --mode: invalid choice: '{mode}' (choose from 'shadow', 'enforce', 'plan')")));
        }
        let affected_by = a.optional("--affected-by");
        if affected_by.is_some() && mode != "plan" {
            return Err("Only plan names the units that a change affects".into());
        }
        let batch_report = a.optional("--batch-report");
        if batch_report.is_some_and(|r| !matches!(r, "bun" | "bun-github")) {
            return Err(err(format!(
                "argument --batch-report: invalid choice: '{}' (choose from 'bun', 'bun-github')",
                batch_report.unwrap_or_default()
            )));
        }
        let listings = a.optional("--listings").unwrap_or("names");
        if !matches!(listings, "names" | "exact") {
            return Err(err(format!(
                "argument --listings: invalid choice: '{listings}' (choose from 'exact', 'names')"
            )));
        }
        let patterns = |key| {
            a.all(key)
                .iter()
                .map(|s| Pattern::new(&marked(s)))
                .collect()
        };
        let rate = a.optional("--audit-rate").unwrap_or("0.1");
        Ok(Self {
            root: Repo::new(Path::new(a.optional("--workdir").unwrap_or(".")))?
                .path()
                .to_owned(),
            store,
            job,
            template,
            batch,
            batch_report: batch_report.map(Into::into),
            cwd: marked(a.optional("--cwd").unwrap_or("")),
            mode: mode.into(),
            allow_names,
            discover: patterns("--discover"),
            strip: marked(a.optional("--strip").unwrap_or("")),
            ignore,
            scratch: a
                .all("--scratch")
                .iter()
                .map(|s| marked(s.trim_matches('/')))
                .collect(),
            symbols: patterns("--symbols"),
            proofs: a.all("--proof-store").iter().map(PathBuf::from).collect(),
            audit_book: a.optional("--audit-book").map(PathBuf::from),
            log: a.optional("--log").map(PathBuf::from),
            host: !a.has("--no-host"),
            network: a.has("--allow-network"),
            names_mode: listings == "names",
            audit_rate: cache::parse_audit_rate(rate).map_err(err)?,
            shard: i - 1,
            shards: n,
            partition,
            shard_run: a.optional("--shard-run").map(str::to_owned),
            affected_by: affected_by.map(str::to_owned),
            pinned: a
                .optional("--pin-file")
                .map(trace_cli::lines)
                .transpose()?
                .unwrap_or_default()
                .into_iter()
                .collect(),
        })
    }
    fn units(&self, w: &Workspace) -> Vec<String> {
        if let Some(ns) = &self.allow_names {
            return ns.clone();
        }
        let mut ns = w
            .entries
            .iter()
            .filter(|(p, e)| {
                e.kind == "blob"
                    && e.mode != "untracked"
                    && self.discover.iter().any(|g| g.matches(p))
            })
            .filter_map(|(p, _)| p.strip_prefix(&self.strip).map(str::to_owned))
            .collect::<Vec<_>>();
        ns.sort_by(|a, b| paths::compare(a, b));
        ns
    }
}
struct Batch {
    count: usize,
    seconds: Value,
    code: i32,
    output: String,
}
fn batch(config: &Settings, template: &[String], units: &[String]) -> Result<Batch> {
    let mut argv = Vec::new();
    let units = super::sorted(units);
    for part in template {
        if part.contains("{}") {
            for n in &units {
                argv.push(workspace::path(&part.replace("{}", n))?);
            }
        } else {
            argv.push(workspace::path(part)?);
        }
    }
    let Some(exe) = argv.first() else {
        return Err("Empty batch command".into());
    };
    let mut cmd = Command::new(exe);
    cmd.args(&argv[1..])
        .current_dir(config.root.join(workspace::path(&config.cwd)?));
    let mut out = tempfile::tempfile().map_err(|e| e.to_string())?;
    cmd.stdout(out.try_clone().map_err(|e| e.to_string())?)
        .stderr(out.try_clone().map_err(|e| e.to_string())?);
    let clock = Instant::now();
    let st = cmd.status().map_err(|e| files::error(exe, e))?;
    let mut output = Vec::new();
    {
        use std::io::{Read, Seek, Write};
        out.seek(std::io::SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        out.read_to_end(&mut output).map_err(|e| e.to_string())?;
        if let Some(p) = &config.log {
            fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(p)
                .and_then(|mut f| f.write_all(&output))
                .map_err(|e| files::error(p, e))?;
        }
    }
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        st.code().unwrap_or_else(|| -st.signal().unwrap_or(1))
    };
    #[cfg(not(unix))]
    let code = st.code().unwrap_or(2);
    Ok(Batch {
        count: units.len(),
        output: String::from_utf8_lossy(&output).into_owned(),
        code,
        seconds: Value::Number(format!("{:.3}", clock.elapsed().as_secs_f64())),
    })
}
fn bun_file_count(line: &str) -> Option<&str> {
    let mut words = line.strip_prefix("Ran ")?.split(' ');
    let digits = |s: &&str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    words.next().filter(digits)?;
    let kind = words.next()?;
    if !matches!(kind, "test" | "tests") || words.next()? != "across" {
        return None;
    }
    let count = words.next().filter(digits)?;
    matches!(words.next()?, "file." | "files.").then_some(count)
}

/// Bun emits a group per file under Actions. Match the actual dispatch,
/// not the original suite or the planner's order.
fn github_batch_complete(output: &str, units: &[String], passed: bool) -> bool {
    let mut remaining = super::sorted(units).into_iter();
    let mut inside = false;
    let mut totals = BTreeMap::new();
    for line in output.lines() {
        if let Some(header) = line.strip_prefix("::group::") {
            let Some(name) = header.strip_suffix(':') else {
                return false;
            };
            let path = name.strip_prefix("./").unwrap_or(name);
            if inside || !totals.is_empty() || remaining.next().map(String::as_str) != Some(path) {
                return false;
            }
            inside = true;
        } else if line == "::endgroup::" {
            if !inside {
                return false;
            }
            inside = false;
        } else if passed && (line.starts_with("(fail)") || line.starts_with("# Unhandled error")) {
            return false;
        } else if passed && !inside {
            if let Some((count, key @ ("pass" | "skip" | "todo" | "fail"))) =
                line.trim_start_matches(' ').split_once(' ')
            {
                if count.len() > 9 || !count.bytes().all(|b| b.is_ascii_digit()) {
                    return false;
                }
                let Ok(value) = count.parse::<u64>() else {
                    return false;
                };
                if totals.insert(key, value).is_some() {
                    return false;
                }
            }
        }
    }
    if inside || remaining.next().is_some() {
        return false;
    }
    if !passed {
        return true;
    }
    let last = output.lines().next_back().unwrap_or_default();
    totals.contains_key("pass")
        && totals.get("fail") == Some(&0)
        && bun_file_count(last).is_some()
        && last.split(' ').nth(1) == Some(totals.values().sum::<u64>().to_string().as_str())
}

/// A summary can describe a partial batch even on success. Only narrow a
/// failed retry for a single final report covering this worker's dispatch.
fn batch_failures(
    batch: &Batch,
    units: &[String],
    github: bool,
) -> Result<Option<BTreeSet<String>>> {
    let output = batch.output.trim_end();
    if github && !github_batch_complete(output, units, batch.code == 0) {
        if batch.code == 0 {
            return Err("Incomplete or inconsistent Bun GitHub Actions batch report".into());
        }
        return Ok(None);
    }
    let mut summaries = output.lines().filter_map(bun_file_count);
    let Some(count) = summaries.next() else {
        return Ok(None);
    };
    if count != units.len().to_string() || summaries.next().is_some() {
        if batch.code == 0 {
            return Err("Bun batch summary does not match the requested files".into());
        }
        return Ok(None);
    }
    if batch.code == 0
        || output
            .lines()
            .next_back()
            .and_then(bun_file_count)
            .is_none()
        || !units.iter().all(|n| crate::reports::bun_recognizes(n))
    {
        return Ok(None);
    }
    let named = crate::reports::bun_failed(output);
    let all: BTreeSet<&String> = units.iter().collect();
    Ok((!named.is_empty() && named.iter().all(|n| all.contains(n))).then_some(named))
}
fn record(
    config: &Settings,
    dir: &Path,
    repo: &Repo,
    commit: &str,
    run: &[String],
    epochs: &BTreeMap<String, u64>,
    on_failure: impl Fn(&str) -> Result<()>,
) -> Result<Map> {
    if run.is_empty() {
        return Ok(Map::new());
    }
    let tmp = crate::run::private_dir("lit-coverage-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let mut reports = BTreeMap::new();
    let mut each = Vec::new();
    let mut seen = BTreeMap::new();
    let mut slots = Vec::new();
    for (i, name) in run.iter().enumerate() {
        let args = invocation::expand(&config.template, name, !config.symbols.is_empty());
        if i == 0 {
            slots = invocation::slots(&args);
        }
        let argv = args
            .into_iter()
            .map(|part| {
                part.unwrap_or_else(|| {
                    let dir = tmp.path().join(i.to_string());
                    reports.insert(name.clone(), dir.join("lcov.info"));
                    format!(
                        "--coverage-dir={}",
                        paths::path_key(dir.as_os_str().as_encoded_bytes())
                    )
                })
            })
            .collect();
        let pair = (name.clone(), argv);
        if let Some(&index) = seen.get(name) {
            each[index] = pair;
        } else {
            seen.insert(name.clone(), each.len());
            each.push(pair);
        }
    }
    let mut single_opens = BTreeMap::new();
    let mut bundle = Recording::new(
        repo,
        commit,
        Some(&config.root),
        &config.ignore,
        config.log.as_deref(),
        true,
    )?
    .units_with_failures(
        UnitSource::Each(&each),
        &config.cwd,
        &config.scratch,
        (!config.symbols.is_empty()).then_some(&mut single_opens),
        on_failure,
    )?;
    if !slots.is_empty() {
        if let Value::Object(fields) = &mut bundle {
            fields.insert("lcov_slots".into(), Value::Array(slots));
        }
    }
    if !config.symbols.is_empty() {
        for (oid, table) in symbols::records(
            &config.root,
            &config.cwd,
            &mut bundle,
            &reports,
            &config.symbols,
            &single_opens,
        )? {
            let file = plan::symbol_path(dir, &oid)?;
            if !file.exists() {
                save(&file, &table)?;
            }
        }
    }
    for (name, u) in bundle.field("units")?.object()? {
        if u.field("exit_code")? == &0u64.into() && !u.field("incomplete")?.truthy() {
            save(
                &crate::store::unit_record(dir, name, epochs[name])?,
                &plan::slice(&bundle, name)?,
            )?;
        }
    }
    let Value::Object(mut data) = bundle else {
        unreachable!()
    };
    let Some(Value::Object(units)) = data.remove("units") else {
        unreachable!()
    };
    Ok(units)
}
fn sort_names(mut list: Vec<String>) -> Vec<String> {
    list.sort_by(|a, b| paths::compare(a, b));
    list
}
fn execute(config: &Settings) -> Result<Value> {
    let repo = Repo::new(&config.root)?;
    let dir = job_dir(&config.store, &config.job)?;
    let started = cache::iso(jiff::Timestamp::now());
    let db = config.store.join("digests.json");
    digests::load(&db);
    let mut work = Workspace::new(&repo, "HEAD", Some(&config.root))?;
    let mut units = config.units(&work);
    if config.shards > 1 || config.shard_run.is_some() || config.partition.is_some() {
        units = sort_names(units);
        units.dedup();
    }
    let (population, partition_plan) = if let Some(partition) = &config.partition {
        let (mine, digest) = partition.select(&units)?;
        (Some(std::mem::replace(&mut units, mine)), Some(digest))
    } else {
        (None, None)
    };
    let epochs = units
        .iter()
        .map(|n| Ok((n.clone(), crate::store::unit_generation(&dir, n)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let mut since = config
        .affected_by
        .as_deref()
        .map(|rev| plan::Since::new(&repo, rev))
        .transpose()?;
    // Membership, sampling and late-writer checks use one observation.
    let book = audit::Audits::load(config)?;
    let signers = config.audit_book.as_ref().map(|_| &book["signers"]);
    let mut decisions = plan::from_store(
        &dir,
        crate::proof::index::Index::with_audits(&dir, signers),
        &units,
        &mut work,
        config,
        Some(&epochs),
        since.as_mut(),
    )?;
    for other in &config.proofs {
        let waiting = units
            .iter()
            .filter(|n| epochs[*n] == 0 && !decisions[*n].reuse())
            .cloned()
            .collect::<Vec<_>>();
        if waiting.is_empty() {
            break;
        }
        let other_dir = job_dir(other, &config.job)?;
        for (name, mut d) in plan::from_store(
            &other_dir,
            crate::proof::index::Index::with_audits(&other_dir, signers),
            &waiting,
            &mut work,
            config,
            None,
            since.as_mut(),
        )? {
            if d.reuse() {
                d.proof = Some(other.clone());
                decisions.insert(name, d);
            }
        }
    }
    for (name, decision) in &mut decisions {
        if decision.reuse() && crate::store::unit_generation(&dir, name)? != epochs[name] {
            *decision = plan::Decision::miss("disproved");
        }
    }
    let audits = audit::Audits::new(
        book,
        config,
        population.as_deref().unwrap_or(&units),
        &decisions,
        &work.commit,
    )?;
    let to_run = match config.mode.as_str() {
        "shadow" => units.clone(),
        "plan" => Vec::new(),
        _ => units
            .iter()
            .filter(|n| !decisions[*n].reuse() || audits.chosen.contains(*n))
            .cloned()
            .collect(),
    };
    let (mut to_run, shard_plan) =
        if (config.shards > 1 && config.mode != "plan") || config.shard_run.is_some() {
            let (mine, digest, skipped) =
                shards::claim(&dir, &work.commit, &units, &decisions, to_run, config)?;
            (mine, Some((digest, skipped)))
        } else {
            (to_run, None)
        };
    let here = to_run.iter().cloned().collect::<BTreeSet<_>>();
    let batched = config
        .batch
        .as_ref()
        .filter(|v| config.mode == "enforce" && !to_run.is_empty() && !v.is_empty())
        .map(|t| batch(config, t, &to_run))
        .transpose()?;
    let batch_ok = batched.as_ref().is_some_and(|b| b.code == 0);
    let named = match (&batched, config.batch_report.as_deref()) {
        (Some(b), Some(report)) => batch_failures(b, &to_run, report == "bun-github")?,
        _ => None,
    };
    if batch_ok {
        to_run.clear();
    } else if let Some(n) = &named {
        to_run = n.iter().cloned().collect();
    }
    let ran = record(
        config,
        &dir,
        &repo,
        &work.commit,
        &to_run,
        &epochs,
        |name| {
            // Retire a disproved prediction before another trace or coverage
            // processing can interrupt the run. Shadow runs count locally too.
            if decisions[name].reuse() {
                crate::store::invalidate(&crate::store::unit_counter(&dir, name)?)?;
                audits.disprove(config, name)?;
            }
            Ok(())
        },
    )?;
    let mut failed = Vec::new();
    let mut unsound = Vec::new();
    let mut reads = Map::new();
    let mut ran_seconds = Seconds::default();
    let mut unrecorded = Map::new();
    for (name, u) in &ran {
        ran_seconds.add(u.get("seconds").filter(|s| s.truthy()))?;
        if u.field("exit_code")? == &0u64.into() && u.field("incomplete")?.truthy() {
            let first = |key| match u.get(key) {
                Some(Value::Array(items)) => Value::Array(items.iter().take(10).cloned().collect()),
                _ => Value::Array(vec![]),
            };
            unrecorded.insert(
                name.clone(),
                object([
                    ("incomplete", u.field("incomplete")?.clone()),
                    ("unknown", first("unknown")),
                    ("rewritten", first("rewritten")),
                    ("unresolved", first("unresolved")),
                ]),
            );
        }
        if u.field("exit_code")? != &0u64.into() {
            failed.push(name.clone());
            if decisions[name].reuse() {
                unsound.push(name.clone());
            }
            reads.insert(
                name.clone(),
                object([
                    ("tracked", u.field("tracked")?.clone()),
                    (
                        "listings",
                        names(super::sorted(u.field("listings")?.object()?.keys())),
                    ),
                    ("absent", u.field("absent")?.clone()),
                    ("incomplete", u.field("incomplete")?.clone()),
                ]),
            );
        }
    }
    if let Some(b) = &batched {
        ran_seconds.add(Some(&b.seconds))?;
    }
    let checked = audits.finish(config, &here, &ran, batch_ok || named.is_some())?;
    let predicted = units
        .iter()
        .filter(|n| decisions[*n].reuse())
        .collect::<Vec<_>>();
    let mut predicted_seconds = Seconds::default();
    // Only an unsharded shadow run measures the whole prediction. An audit
    // sample or one worker's traces cannot stand in for the suite.
    let measured = config.mode == "shadow"
        && config.shards == 1
        && config.partition.is_none()
        && predicted.iter().all(|n| {
            matches!(
                ran.get(*n).and_then(|u| u.get("seconds")),
                Some(Value::Number(_))
            )
        });
    for n in &predicted {
        if measured {
            predicted_seconds.add(ran[*n].get("seconds"))?;
        } else {
            predicted_seconds.add(Some(&decisions[*n].seconds()))?;
        }
    }
    let mut first = BTreeMap::<String, u64>::new();
    let mut functions = 0u64;
    let mut proofs = 0u64;
    for d in decisions.values() {
        let k = if d.reuse() {
            "reusable"
        } else {
            d.reasons[0].field("kind")?.string()?
        };
        *first.entry(k.into()).or_default() += 1;
        functions += u64::from(d.reuse() && !d.functions.is_empty());
        proofs += u64::from(d.reuse() && d.proof.is_some());
    }
    let failed = sort_names(failed);
    let starved = decisions.len() >= 10
        && predicted.is_empty()
        && decisions.values().filter(|d| d.prior.is_some()).count() * 2 >= decisions.len();
    let reused = if config.mode == "enforce" {
        predicted.len() - audits.chosen.len()
    } else {
        0
    };
    let mut row = object([
        ("job", marked(&config.job).as_str().into()),
        ("mode", config.mode.as_str().into()),
        (
            "shard",
            Value::String(format!("{}/{}", config.shard + 1, config.shards)),
        ),
        ("commit", work.commit.as_str().into()),
        ("started", Value::String(started)),
        ("units", (units.len() as u64).into()),
        ("predicted_reusable", (predicted.len() as u64).into()),
        (
            "ran",
            (batched.as_ref().map_or(ran.len(), |b| b.count) as u64).into(),
        ),
        (
            "batch",
            batched
                .as_ref()
                .map(|b| {
                    object([
                        ("files", (b.count as u64).into()),
                        ("seconds", b.seconds.clone()),
                        ("exit_code", Value::Number(b.code.to_string())),
                        ("traced_after", Value::Bool(!to_run.is_empty())),
                        ("traced", (to_run.len() as u64).into()),
                    ])
                })
                .unwrap_or(Value::Null),
        ),
        ("reused", (reused as u64).into()),
        ("audited", (audits.chosen.len() as u64).into()),
        ("failed", names(failed.iter().take(200))),
        ("unsound", names(&sort_names(unsound))),
        ("seconds_ran", ran_seconds.rounded()),
        ("seconds_predicted_reusable", predicted_seconds.rounded()),
        (
            "first_reasons",
            Value::Object(first.into_iter().map(|(k, v)| (k, v.into())).collect()),
        ),
        ("reusable_by_function", functions.into()),
        ("reusable_by_proof", proofs.into()),
        ("signer_audits", checked),
        ("starved", Value::Bool(starved)),
        ("exit_code", u64::from(!failed.is_empty()).into()),
    ]);
    if let (Some((digest, skipped)), Value::Object(fields)) = (&shard_plan, &mut row) {
        fields.insert("shard_plan".into(), Value::String(digest.clone()));
        fields.insert("shard_reused".into(), (skipped.len() as u64).into());
    }
    if let (Some(group), Some(digest), Some(all), Value::Object(fields)) =
        (&config.partition, partition_plan, population, &mut row)
    {
        fields.insert(
            "partition".into(),
            Value::String(format!("{}/{}", group.index, group.count)),
        );
        fields.insert("partition_plan".into(), Value::String(digest));
        fields.insert("population".into(), (all.len() as u64).into());
    }
    cache::append(&dir.join("ledger.jsonl"), &row)?;
    digests::flush(&db)?;
    let Value::Object(mut result) = row else {
        unreachable!()
    };
    if let (Some(run), Some((_, skipped))) = (&config.shard_run, shard_plan) {
        let executed = if batched.is_some() {
            super::sorted(&here)
        } else {
            super::sorted(ran.keys())
        };
        result.insert("shard_run".into(), Value::String(run.clone()));
        result.insert("shard_executed".into(), names(executed));
        result.insert("shard_skipped".into(), names(&skipped));
    }
    if let Some(since) = &since {
        let affected = decisions
            .iter()
            .filter(|(_, d)| !d.affected.is_empty())
            .map(|(n, d)| (n.clone(), Value::Array(d.affected.clone())))
            .collect();
        result.insert("affected_by".into(), since.commit().into());
        result.insert("affected".into(), Value::Object(affected));
    }
    // A retry consumes the full failure set. Only history samples names.
    result.insert("failed".into(), names(&failed));
    result.insert("reusable".into(), names(predicted));
    result.insert("failed_reads".into(), Value::Object(reads));
    // Files that passed but saved no record, and why: the next run cannot reuse them.
    result.insert("unrecorded".into(), Value::Object(unrecorded));
    result.insert(
        "decisions".into(),
        Value::Object(
            decisions
                .into_iter()
                .filter(|(_, d)| !d.reuse())
                .map(|(n, d)| (n, d.json()))
                .collect(),
        ),
    );
    Ok(Value::Object(result))
}
fn run(argv: &[String]) -> Result<i32> {
    let err = |e| args::error("cached-units", HELP, e);
    let a = Args::with_options(
        argv,
        &[
            "--store",
            "--job",
            "--workdir",
            "--cwd",
            "--each",
            "--batch",
            "--batch-report",
            "--units-file",
            "--discover",
            "--strip",
            "--proof-store",
            "--audit-book",
            "--mode",
            "--affected-by",
            "--audit-rate",
            "--listings",
            "--ignore-env",
            "--log",
            "--receipt",
            "--list",
            "--shard",
            "--partition",
            "--partition-file",
            "--shard-run",
            "--pin-file",
            "--symbols",
            "--scratch",
        ],
        &["--allow-network", "--no-host", "--strict-env"],
        &[],
    )
    .map_err(err)?;
    if !a.positional.is_empty() {
        return Err(err(format!(
            "unrecognized arguments: {}",
            a.positional.join(" ")
        )));
    }
    let settings = Settings::parse(&a)?;
    let result = execute(&settings)?;
    if let Some(p) = a.optional("--receipt") {
        save(Path::new(p), &result)?;
    }
    let exits = result.field("exit_code")?.number()? as i32;
    if let Some(p) = a.optional("--list") {
        let mut text = String::new();
        let listed = result.get("affected").unwrap_or(result.field("decisions")?);
        for n in super::sorted(listed.object()?.keys()) {
            text.push_str(&paths::utf8(n)?);
            text.push_str(if cfg!(windows) { "\r\n" } else { "\n" });
        }
        fs::write(p, text).map_err(|e| files::error(Path::new(p), e))?;
    }
    let Value::Object(mut brief) = result else {
        unreachable!()
    };
    for k in ["decisions", "reusable", "shard_executed", "shard_skipped"] {
        brief.remove(k);
    }
    let failed = brief["failed"].array()?.len();
    brief.insert("failed".into(), (failed as u64).into());
    if let Some(all) = brief.get("affected") {
        let count = all.object()?.len() as u64;
        brief.insert("affected".into(), count.into());
    }
    println!("{}", paths::sorted(&Value::Object(brief), true));
    Ok(exits)
}
pub fn command(argv: &[String]) -> i32 {
    super::dispatch(argv, HELP, run)
}

pub fn check_shards(argv: &[String]) -> i32 {
    super::dispatch(argv, check::HELP, check::run)
}
