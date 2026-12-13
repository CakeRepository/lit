//! Read-only observations of delivery after a PR merges. No data here can admit a landing.
use crate::{
    args::Args,
    collect::repository_parts,
    github::Client,
    json::{self, object, Value},
    propose::encode,
    snapshot::valid_oid,
};
use jiff::Timestamp;
use std::collections::BTreeSet;

type Result<T> = std::result::Result<T, String>;
const HELP: &str = include_str!("help/delivery.txt");

struct Target<'a> {
    repo: &'a str,
    pr: u64,
    workflow: &'a str,
    job: &'a str,
    artifact: Option<&'a str>,
    environment: Option<&'a str>,
    context: Option<&'a str>,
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
        let a = Args::parse(
            arguments,
            &[
                "--pr",
                "--workflow",
                "--job",
                "--artifact",
                "--environment",
                "--context",
                "--run",
            ],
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
        let artifact = a.optional("--artifact");
        let environment = a.optional("--environment");
        let context = a.optional("--context");
        if [Some(job), artifact, environment, context]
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
            artifact,
            environment,
            context,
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

struct Landing<'a> {
    branch: &'a str,
    sha: &'a str,
    merged: Timestamp,
}

enum Observation {
    Observed(Value),
    Unconfirmed(&'static str),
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
                    observed.push((stamp(&row, "completed_at")?, run_id, row))
                }
                Observation::Unconfirmed(reason) => attempts.push(object([
                    ("run_id", run_id.into()),
                    ("reason", reason.into()),
                ])),
            }
        }
        observed.sort_by_key(|(end, n, _)| (*end, *n));
        let mut first = observed.into_iter().next();
        let mut timing = std::collections::BTreeMap::new();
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
                to_merge = elapsed(start, landing.merged)?;
                if let Some((end, _, _)) = &first {
                    to_job = elapsed(start, *end)?;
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
            let cmp = client.get(&format!(
                "{root}/compare/{}...{sha}?per_page=1",
                landing.sha
            ))?;
            if text(&cmp, "status")? != "ahead"
                || text(cmp.field("merge_base_commit")?, "sha")? != landing.sha
            {
                return Ok(Unconfirmed("merge is not an ancestor"));
            }
        }
        let attempt = run.field("run_attempt")?.number()?;
        if attempt == 0 {
            return Err("Invalid run attempt".into());
        }
        let path = format!("{root}/actions/runs/{n}");
        let jobs = list(client, &format!("{path}/attempts/{attempt}/jobs"), "jobs")?;
        let mut matching = jobs.iter().filter(|v| text(v, "name") == Ok(self.job));
        let Some(job) = matching.next() else {
            return Ok(Unconfirmed("job missing"));
        };
        if matching.next().is_some() {
            return Ok(Unconfirmed("ambiguous job name"));
        }
        if !success(job) {
            return Ok(Unconfirmed("job has not succeeded"));
        }
        if job.field("run_id")?.number()? != n
            || job.field("run_attempt")?.number()? != attempt
            || text(job, "head_sha")? != sha
        {
            return Err("Mismatched job identity".into());
        }
        let start = stamp(job, "started_at")?;
        let end = stamp(job, "completed_at")?;
        let artifact = if let Some(name) = self.artifact {
            let artifacts = list(client, &format!("{path}/artifacts"), "artifacts")?;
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
        let deploy = if let Some(name) = self.environment {
            let Some(record) = deployment(client, &root, name, job)? else {
                return Ok(Unconfirmed("no unique deployment success for this job"));
            };
            record
        } else {
            Value::Null
        };
        Ok(Observed(object([
            ("deployment", deploy),
            ("run_id", n.into()),
            ("attempt", attempt.into()),
            ("job_id", id(job)?.into()),
            ("artifact_id", artifact),
            ("release_sha", sha.into()),
            (
                "relationship",
                if exact { "exact" } else { "descendant" }.into(),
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
        ])))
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
