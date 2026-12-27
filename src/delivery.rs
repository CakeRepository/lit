//! Read-only observations of delivery after a PR merges. No data here can admit a landing.
mod job_set;
mod receipt;
mod source_clock;
mod timeline;

use crate::{
    args::Args,
    collect::repository_parts,
    github::Client,
    json::{self, object, Value},
    propose::encode,
    snapshot::valid_oid,
};
use jiff::Timestamp;
use std::collections::{BTreeMap, BTreeSet};

type Result<T> = std::result::Result<T, String>;
const HELP: &str = include_str!("help/delivery.txt");

struct Target<'a> {
    repo: &'a str,
    pr: u64,
    workflow: &'a str,
    job: &'a str,
    steps: Vec<&'a str>,
    required_jobs: job_set::Requirements<'a>,
    artifact: Option<&'a str>,
    source_receipt: Option<&'a str>,
    environment: Option<&'a str>,
    context: Option<&'a str>,
    parallel: Option<(&'a str, &'a str)>,
    timeline: bool,
    source_clock: bool,
    run: Option<u64>,
}

fn positive(s: &str) -> Result<u64> {
    s.parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| "Expected a positive ID".into())
}

impl<'a> Target<'a> {
    fn parse(arguments: &'a [String]) -> Result<Self> {
        let a = Args::with_options(
            arguments,
            &[
                "--pr",
                "--workflow",
                "--job",
                "--step",
                "--verify-job",
                "--verify-step",
                "--artifact",
                "--source-receipt",
                "--environment",
                "--context",
                "--prepare-job",
                "--gate-job",
                "--run",
            ],
            &["--timeline", "--source-clock"],
            &[],
        )?;
        let [repo] = a.positional[..] else {
            return Err("Expected OWNER/REPO".into());
        };
        repository_parts(repo)?;
        let workflow = a.required("--workflow")?;
        if !workflow
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !(workflow.ends_with(".yml") || workflow.ends_with(".yaml"))
        {
            return Err("Expected a workflow filename".into());
        }
        let job = a.required("--job")?;
        let steps = a.all("--step").to_vec();
        let mut names = BTreeSet::new();
        if steps
            .iter()
            .any(|s| s.trim().is_empty() || !names.insert(*s))
        {
            return Err("Expected distinct, nonempty --step names".into());
        }
        let artifact = a.optional("--artifact");
        let source_receipt = a.optional("--source-receipt");
        if source_receipt.is_some()
            && (a.all("--run").len() != 1 || a.all("--source-receipt").len() != 1)
        {
            return Err("Expected one --run and one --source-receipt".into());
        }
        let environment = a.optional("--environment");
        let context = a.optional("--context");
        let parallel = match (a.optional("--prepare-job"), a.optional("--gate-job")) {
            (None, None) => None,
            (Some(p), Some(g))
                if !p.trim().is_empty()
                    && !g.trim().is_empty()
                    && p != g
                    && p != job
                    && g != job =>
            {
                Some((p, g))
            }
            _ => {
                return Err(
                    "Specify both --prepare-job and --gate-job with distinct job names".into(),
                )
            }
        };
        if [Some(job), artifact, source_receipt, environment, context]
            .into_iter()
            .flatten()
            .any(|v| v.trim().is_empty())
        {
            return Err("Expected a nonempty job, artifact, environment or context name".into());
        }
        Ok(Self {
            repo,
            pr: positive(a.required("--pr")?)?,
            workflow,
            job,
            steps,
            required_jobs: job_set::parse(&a, job, parallel)?,
            artifact,
            source_receipt,
            environment,
            context,
            parallel,
            timeline: a.has("--timeline"),
            source_clock: a.has("--source-clock"),
            run: a.optional("--run").map(positive).transpose()?,
        })
    }
}

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.field(key)?.string()
}
fn stamp(v: &Value, key: &str) -> Result<Timestamp> {
    text(v, key)?.parse().map_err(|_| format!("Invalid {key}"))
}
fn elapsed(a: Timestamp, b: Timestamp) -> Result<Value> {
    if b < a {
        return Err("Inconsistent delivery timestamps".into());
    }
    Ok(Value::from(
        ((b.as_nanosecond() - a.as_nanosecond()) / 1_000_000_000) as u64,
    ))
}
fn id(v: &Value) -> Result<u64> {
    v.field("id")?.number()
}

// Refuse a changing or truncated listing. An incomplete page can hide a duplicate job.
fn list(client: &Client, path: &str, key: &str) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let mut ids = BTreeSet::new();
    let mut expected = None;
    let separator = if path.contains('?') { '&' } else { '?' };
    for page in 1..=10 {
        let body = client.get(&format!("{path}{separator}per_page=100&page={page}"))?;
        let total = body.field("total_count")?.number()?;
        let batch = body.field(key)?.array()?;
        if total > 1000 || expected.replace(total).is_some_and(|n| n != total) {
            break;
        }
        for row in batch {
            if !ids.insert(id(row)?) {
                return Err("Duplicate delivery record".into());
            }
            rows.push(row.clone());
        }
        if rows.len() as u64 == total {
            return Ok(rows);
        }
        if batch.len() != 100 {
            break;
        }
    }
    Err(format!("Incomplete or changing {key} listing"))
}

fn success(v: &Value) -> bool {
    text(v, "status") == Ok("completed") && text(v, "conclusion") == Ok("success")
}

fn unique_job<'a>(jobs: &'a [Value], name: &str) -> std::result::Result<&'a Value, &'static str> {
    let mut matches = jobs.iter().filter(|v| text(v, "name") == Ok(name));
    let job = matches.next().ok_or("job missing")?;
    if matches.next().is_some() {
        return Err("ambiguous job name");
    }
    if !success(job) {
        return Err("job has not succeeded");
    }
    Ok(job)
}

fn check_job_identity(run: &Value, job: &Value) -> Result<()> {
    if job.field("run_id")?.number()? != id(run)?
        || job.field("run_attempt")?.number()? != run.field("run_attempt")?.number()?
        || text(job, "head_sha")? != text(run, "head_sha")?
    {
        return Err("Mismatched job identity".into());
    }
    Ok(())
}

// A partial rerun can copy a completed job into the new listing with a new
// id and attempt number, but its original timestamps. Validate the row even
// when it contributes no work to this attempt.
fn current_job_span(run: &Value, job: &Value) -> Result<Option<(Timestamp, Timestamp)>> {
    check_job_identity(run, job)?;
    let created = stamp(run, "created_at")?;
    let boundary =
        if run.get("run_started_at").is_none() && run.field("run_attempt")?.number()? == 1 {
            created
        } else {
            stamp(run, "run_started_at")?
        };
    let start = stamp(job, "started_at")?;
    let end = stamp(job, "completed_at")?;
    if boundary < created || start < created || end < start {
        return Err("Inconsistent delivery timestamps".into());
    }
    if start < boundary {
        if end > boundary {
            return Err("Job crosses a delivery attempt boundary".into());
        }
        return Ok(None);
    }
    Ok(Some((start, end)))
}

// The attempt's job record already includes its steps. Match by exact name,
// but use the step numbers for order: timestamps can tie and numbers can skip.
fn step_evidence(
    job: &Value,
    additional_job: Option<&str>,
    required: &[&str],
    start: Timestamp,
    end: Timestamp,
) -> Result<Observation> {
    let mut by_name = BTreeMap::new();
    let mut numbers = BTreeSet::new();
    for step in job.field("steps")?.array()? {
        let number = step.field("number")?.number()?;
        if number == 0 || !numbers.insert(number) {
            return Err("Invalid or duplicate delivery step number".into());
        }
        // A skipped duplicate makes a name ambiguous too.
        by_name
            .entry(text(step, "name")?)
            .and_modify(|row| *row = None)
            .or_insert(Some((number, step)));
    }
    let mut evidence = Vec::new();
    let mut last_number = 0;
    let mut last_end = start;
    for &name in required {
        let mismatch = |reason| Observation::Mismatch {
            job: additional_job.map(str::to_owned),
            step: Some(name.into()),
            reason,
        };
        let (number, step) = match by_name.get(name) {
            None => return Ok(mismatch("step missing")),
            Some(None) => return Ok(mismatch("ambiguous step name")),
            Some(Some(row)) => *row,
        };
        if !success(step) {
            return Ok(mismatch("step has not succeeded"));
        }
        if number <= last_number {
            return Ok(mismatch("step out of order"));
        }
        let began = stamp(step, "started_at")?;
        let finished = stamp(step, "completed_at")?;
        if began < last_end || finished < began || finished > end {
            return Err("Inconsistent delivery step timestamps".into());
        }
        evidence.push(object([
            ("name", name.into()),
            ("number", number.into()),
            ("started_at", step.field("started_at")?.clone()),
            ("completed_at", step.field("completed_at")?.clone()),
        ]));
        last_number = number;
        last_end = finished;
    }
    Ok(Observation::Observed(Value::Array(evidence)))
}

// Both intervals must belong to the same successful attempt. Only their
// intersection is observed overlap. The time after both finish includes waits.
fn preparation(
    run: &Value,
    jobs: &[Value],
    names: (&str, &str),
    delivery: Timestamp,
) -> Result<Option<Value>> {
    let (Ok(prep), Ok(gate)) = (unique_job(jobs, names.0), unique_job(jobs, names.1)) else {
        return Ok(None);
    };
    let (Some((p0, p1)), Some((g0, g1))) =
        (current_job_span(run, prep)?, current_job_span(run, gate)?)
    else {
        return Ok(None);
    };
    let ready = p1.max(g1);
    if ready > delivery {
        return Ok(None);
    }
    let start = p0.max(g0);
    Ok(Some(object([
        ("prepare_job", names.0.into()),
        ("prepare_job_id", id(prep)?.into()),
        ("gate_job", names.1.into()),
        ("gate_job_id", id(gate)?.into()),
        ("prepare_seconds", elapsed(p0, p1)?),
        ("gate_seconds", elapsed(g0, g1)?),
        ("overlap_seconds", elapsed(start, start.max(p1.min(g1)))?),
        ("gate_to_ready_seconds", elapsed(g1, ready)?),
        ("ready_to_job_start_seconds", elapsed(ready, delivery)?),
    ])))
}

fn ahead(client: &Client, root: &str, base: &str, tip: &str) -> Result<bool> {
    let cmp = client.get(&format!("{root}/compare/{base}...{tip}?per_page=1"))?;
    Ok(text(&cmp, "status")? == "ahead" && text(cmp.field("merge_base_commit")?, "sha")? == base)
}

struct Landing<'a> {
    branch: &'a str,
    sha: &'a str,
    merged: Timestamp,
}

enum Observation {
    Observed(Value),
    Unconfirmed(&'static str),
    Mismatch {
        job: Option<String>,
        step: Option<String>,
        reason: &'static str,
    },
}

// A run can visit several environments, or visit one environment several times.
// Only an Actions deployment whose success links to this exact job counts.
fn deployment(client: &Client, root: &str, name: &str, job: &Value) -> Result<Option<Value>> {
    let sha = text(job, "head_sha")?;
    let url = text(job, "html_url")?;
    if !url.starts_with("https://")
        || !url.ends_with(&format!(
            "/actions/runs/{}/job/{}",
            job.field("run_id")?.number()?,
            id(job)?
        ))
    {
        return Err("Invalid deployment job URL".into());
    }
    let mut found = None;
    for d in client.pages(&format!(
        "{root}/deployments?sha={sha}&environment={}",
        encode(name)
    ))? {
        if text(&d, "sha")? != sha
            || text(&d, "environment")? != name
            || d.get("performed_via_github_app")
                .and_then(|a| text(a, "slug").ok())
                != Some("github-actions")
        {
            continue;
        }
        let key = id(&d)?;
        for s in client.pages(&format!("{root}/deployments/{key}/statuses"))? {
            if text(&s, "state")? == "success"
                && text(&s, "environment")? == name
                && text(&s, "log_url")? == url
                && stamp(&s, "created_at")? >= stamp(job, "started_at")?
            {
                if found.is_some() {
                    return Ok(None);
                }
                found = Some(object([
                    ("id", key.into()),
                    ("success_at", s.field("created_at")?.clone()),
                    ("created_at", d.field("created_at")?.clone()),
                    (
                        "created_to_start_seconds",
                        elapsed(stamp(&d, "created_at")?, stamp(job, "started_at")?)?,
                    ),
                ]));
            }
        }
    }
    Ok(found)
}

impl Target<'_> {
    fn observe(&self, client: &Client) -> Result<(Value, bool)> {
        let root = format!("repos/{}", self.repo);
        let pr = client.get(&format!("{root}/pulls/{}", self.pr))?;
        let base = pr.field("base")?;
        if !pr.field("merged")?.boolean()?
            || pr.field("number")?.number()? != self.pr
            || !text(base.field("repo")?, "full_name")?.eq_ignore_ascii_case(self.repo)
        {
            return Err("Expected a merged PR in this repository".into());
        }
        let landing = Landing {
            branch: text(base, "ref")?,
            sha: text(&pr, "merge_commit_sha")?,
            merged: stamp(&pr, "merged_at")?,
        };
        if !valid_oid(landing.sha) || landing.branch.is_empty() {
            return Err("Invalid merge identity".into());
        }
        let runs = match self.run {
            Some(n) => vec![client.get(&format!("{root}/actions/runs/{n}"))?],
            None => list(
                client,
                &format!(
                    "{root}/actions/workflows/{}/runs?head_sha={}",
                    self.workflow, landing.sha
                ),
                "workflow_runs",
            )?,
        };
        let mut observed = Vec::new();
        let mut attempts = Vec::new();
        for run in &runs {
            let run_id = id(run)?;
            match self.match_job(client, &landing, run)? {
                Observation::Observed(row) => {
                    let last = if self.required_jobs.is_empty() {
                        &row
                    } else {
                        row.field("all_jobs")?
                    };
                    observed.push((stamp(last, "completed_at")?, run_id, row))
                }
                Observation::Unconfirmed(reason) => attempts.push(object([
                    ("run_id", run_id.into()),
                    ("reason", reason.into()),
                ])),
                Observation::Mismatch { job, step, reason } => {
                    let mut row = object([("run_id", run_id.into()), ("reason", reason.into())]);
                    if let Value::Object(fields) = &mut row {
                        for (key, name) in [("job", job), ("step", step)] {
                            if let Some(name) = name {
                                fields.insert(key.into(), Value::String(name));
                            }
                        }
                    }
                    attempts.push(row);
                }
            }
        }
        observed.sort_by_key(|(end, n, _)| (*end, *n));
        let mut first = observed.into_iter().next();
        let mut timing = std::collections::BTreeMap::new();
        let mut green_at = None;
        if let Some(context) = self.context {
            let head = text(pr.field("head")?, "sha")?;
            if !valid_oid(head) {
                return Err("Invalid PR source head".into());
            }
            let green = crate::intake::trusted_green_at(
                client,
                text(base.field("repo")?, "full_name")?,
                head,
                context,
                landing.merged,
            )?;
            let mut to_merge = Value::Null;
            let mut to_job = Value::Null;
            if let Some(start) = &green {
                let start = start.parse().map_err(|_| "Invalid green timestamp")?;
                green_at = Some(start);
                to_merge = elapsed(start, landing.merged)?;
                if let Some((_, _, row)) = &first {
                    to_job = elapsed(start, stamp(row, "completed_at")?)?;
                }
            } else {
                first = None;
                timing.insert("reason".into(), "No trusted green status at merge".into());
            }
            timing.insert("source_head".into(), head.into());
            timing.insert("context".into(), context.into());
            timing.insert(
                "trusted_green_at".into(),
                green.map_or(Value::Null, Value::String),
            );
            timing.insert("trusted_green_to_merge_seconds".into(), to_merge);
            timing.insert("trusted_green_to_job_completion_seconds".into(), to_job);
        }
        // Measure only after every requested condition, including trusted green.
        if self.source_clock {
            let clock = source_clock::measure(
                client,
                &format!("{root}/pulls/{}", self.pr),
                &pr,
                landing.merged,
                green_at,
                first
                    .as_ref()
                    .map(|(_, _, row)| stamp(row, "completed_at"))
                    .transpose()?,
            )?;
            timing.insert("source_clock".into(), clock);
        }
        if !self.required_jobs.is_empty() {
            timing.insert(
                "required_jobs".into(),
                job_set::describe(&self.required_jobs),
            );
            if let Some((end, _, Value::Object(row))) = &mut first {
                if let Some(Value::Object(all)) = row.get_mut("all_jobs") {
                    job_set::add_clocks(all, *end, green_at, timing.get("source_clock"))?;
                }
            }
        }
        let found = first.is_some();
        let mut report = object([
            ("repository", self.repo.into()),
            ("pr", self.pr.into()),
            ("branch", landing.branch.into()),
            ("merge_sha", landing.sha.into()),
            ("merged_at", pr.field("merged_at")?.clone()),
            ("workflow", self.workflow.into()),
            ("job", self.job.into()),
            (
                "environment",
                self.environment.map_or(Value::Null, Value::from),
            ),
            (
                "required_artifact",
                self.artifact.map_or(Value::Null, Value::from),
            ),
            (
                "status",
                if found { "observed" } else { "unconfirmed" }.into(),
            ),
            ("first_observed", first.map_or(Value::Null, |(_, _, v)| v)),
            ("unconfirmed_runs", Value::Array(attempts)),
        ]);
        if let Value::Object(fields) = &mut report {
            fields.extend(timing);
            if let Some(name) = self.source_receipt {
                fields.insert("required_source_receipt".into(), name.into());
            }
            if !self.steps.is_empty() {
                fields.insert(
                    "required_steps".into(),
                    Value::Array(self.steps.iter().copied().map(Value::from).collect()),
                );
            }
        }
        Ok((report, found))
    }

    // A failed lookup is different from a complete response with no qualifying observation.
    fn match_job(
        &self,
        client: &Client,
        landing: &Landing<'_>,
        run: &Value,
    ) -> Result<Observation> {
        use Observation::{Observed, Unconfirmed};
        let root = format!("repos/{}", self.repo);
        let n = id(run)?;
        let sha = text(run, "head_sha")?;
        if self.run.is_some_and(|v| v != n)
            || !valid_oid(sha)
            || !text(run.field("repository")?, "full_name")?.eq_ignore_ascii_case(self.repo)
            || !text(run.field("head_repository")?, "full_name")?.eq_ignore_ascii_case(self.repo)
            || text(run, "path")? != format!(".github/workflows/{}", self.workflow)
            || text(run, "head_branch")? != landing.branch
            || !matches!(
                text(run, "event")?,
                "push" | "workflow_dispatch" | "schedule"
            )
        {
            return Ok(Unconfirmed("different release source"));
        }
        if !success(run) {
            return Ok(Unconfirmed("run has not succeeded"));
        }
        let created = stamp(run, "created_at")?;
        if created < landing.merged {
            return Ok(Unconfirmed("run predates merge"));
        }
        let exact = sha == landing.sha;
        if !exact {
            if self.run.is_none() {
                return Ok(Unconfirmed("different SHA"));
            }
            if !ahead(client, &root, landing.sha, sha)? {
                return Ok(Unconfirmed("merge is not an ancestor"));
            }
        }
        let attempt = run.field("run_attempt")?.number()?;
        if attempt == 0 {
            return Err("Invalid run attempt".into());
        }
        let path = format!("{root}/actions/runs/{n}");
        let jobs = list(client, &format!("{path}/attempts/{attempt}/jobs"), "jobs")?;
        let job = match unique_job(&jobs, self.job) {
            Ok(job) => job,
            Err(reason) => return Ok(Unconfirmed(reason)),
        };
        let Some((start, end)) = current_job_span(run, job)? else {
            return Ok(Unconfirmed("delivery job ran in a prior attempt"));
        };
        let steps = if self.steps.is_empty() {
            None
        } else {
            match step_evidence(job, None, &self.steps, start, end)? {
                Observed(rows) => Some(rows),
                mismatch => return Ok(mismatch),
            }
        };
        let all_jobs = if self.required_jobs.is_empty() {
            None
        } else {
            match job_set::measure(&self.required_jobs, run, &jobs, landing.merged, end)? {
                Observed(all) => Some(all),
                mismatch => return Ok(mismatch),
            }
        };
        let parallel = if let Some(names) = self.parallel {
            let Some(times) = preparation(run, &jobs, names, start)? else {
                return Ok(Unconfirmed(
                    "preparation or gate did not uniquely succeed before delivery",
                ));
            };
            Some(times)
        } else {
            None
        };
        let artifacts = if self.artifact.is_some() || self.source_receipt.is_some() {
            list(client, &format!("{path}/artifacts"), "artifacts")?
        } else {
            Vec::new()
        };
        let artifact = if let Some(name) = self.artifact {
            let mut matches = artifacts.iter().filter(|v| text(v, "name") == Ok(name));
            let Some(a) = matches.next() else {
                return Ok(Unconfirmed("artifact missing"));
            };
            if matches.next().is_some() {
                return Ok(Unconfirmed("ambiguous artifact name"));
            }
            let source = a.field("workflow_run")?;
            let when = stamp(a, "created_at")?;
            if a.field("expired")?.boolean()?
                || id(source)? != n
                || text(source, "head_sha")? != sha
                || when < start
                || when > end
            {
                return Ok(Unconfirmed("artifact outside this job or expired"));
            }
            Value::from(id(a)?)
        } else {
            Value::Null
        };
        let receipt = if let Some(name) = self.source_receipt {
            match receipt::verify(client, &root, run, &artifacts, name, end, landing)? {
                receipt::Check::Verified(record) => Some(record),
                receipt::Check::Unconfirmed(why) => return Ok(Unconfirmed(why)),
            }
        } else {
            None
        };
        let release = receipt.as_ref().map_or(sha, |r| r.sha.as_str());
        let deploy = if let Some(name) = self.environment {
            let Some(record) = deployment(client, &root, name, job)? else {
                return Ok(Unconfirmed("no unique deployment success for this job"));
            };
            record
        } else {
            Value::Null
        };
        let mut observation = object([
            ("deployment", deploy),
            ("run_id", n.into()),
            ("attempt", attempt.into()),
            ("job_id", id(job)?.into()),
            ("artifact_id", artifact),
            ("release_sha", release.into()),
            (
                "relationship",
                if release == landing.sha {
                    "exact"
                } else {
                    "descendant"
                }
                .into(),
            ),
            ("created_at", run.field("created_at")?.clone()),
            ("started_at", job.field("started_at")?.clone()),
            ("completed_at", job.field("completed_at")?.clone()),
            ("merge_to_run_seconds", elapsed(landing.merged, created)?),
            ("run_to_job_seconds", elapsed(created, start)?),
            ("job_seconds", elapsed(start, end)?),
            (
                "merge_to_job_completion_seconds",
                elapsed(landing.merged, end)?,
            ),
        ]);
        if let Value::Object(fields) = &mut observation {
            if let Some(record) = receipt {
                fields.insert("workflow_sha".into(), sha.into());
                fields.insert("source_receipt".into(), record.evidence);
            }
            if let Some(all) = all_jobs {
                fields.insert("all_jobs".into(), all);
            }
            if let Some(rows) = steps {
                fields.insert("steps".into(), rows);
            }
            if let Some(times) = parallel {
                fields.insert("preparation".into(), times);
            }
            if self.timeline {
                fields.insert("timeline".into(), timeline::measure(run, &jobs, start)?);
            }
        }
        Ok(Observed(observation))
    }
}

pub fn command(arguments: &[String]) -> i32 {
    if arguments
        .iter()
        .any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        print!("{HELP}");
        return 0;
    }
    match Target::parse(arguments).and_then(|t| t.observe(&Client::new())) {
        Ok((report, found)) => {
            println!("{}", json::pretty(&report));
            i32::from(!found)
        }
        Err(e) => {
            eprintln!("lit delivery: {e}");
            2
        }
    }
}
