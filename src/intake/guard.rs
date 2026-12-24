//! Re-read reviews, source pins, and trusted checks before admitting a reconstructed merge.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
/// A pending status older than this (seconds) is stuck, not close.
const PENDING_FRESH: i64 = 3600;
/// Right after the branch moves, GitHub answers UNKNOWN for open PRs while it recomputes whether
/// they can merge. Such a PR is read again up to this many times, this many seconds apart.
const SETTLE_READS: usize = 6;
const SETTLE_PAUSE: u64 = 5;
/// The same for the PR of a batch, whose own checks have passed: the seconds between reads.
const SETTLING: [u64; 3] = [2, 3, 5];
/// How many pull requests lit asks about at once.
pub(super) const MANY: usize = 25;
/// The same, and how many tests of batches, as far as GitHub keeps up with that.
static PULLS: AtomicUsize = AtomicUsize::new(MANY);
static TESTS: AtomicUsize = AtomicUsize::new(10);
pub(super) const PREFIX: &str = "codex/ci/lit-v1/";
/// Whether lit gives such a name to the branch of a batch or to a record of its own: no batch takes one along.
pub(crate) fn reserved(branch: &str) -> bool {
    branch.starts_with(PREFIX) || branch.starts_with("lit/")
}
pub(super) fn pin(n: u64) -> String {
    format!("refs/heads/lit/ready/{n}")
}
pub(super) fn rejected(n: u64) -> String {
    format!("refs/heads/lit/rejected/{n}")
}
pub(super) fn batch_name(base: &str, tip: &str) -> String {
    format!("{PREFIX}{base}/{tip}")
}
pub(super) fn oid(s: &str) -> bool {
    s.len() == 40 && crate::snapshot::valid_oid(s)
}
pub(super) fn run_id<'a>(repository: &str, url: &'a str) -> Option<&'a str> {
    let id = url.strip_prefix(&format!("https://github.com/{repository}/actions/runs/"))?;
    (!id.is_empty() && !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}
/// Stands for the file of a job where it is a commit status that a workflow posted, or what another
/// App reports.
pub(super) const POSTED: &str = "status";
pub(super) const OUTSIDE: &str = "app";
/// Where the answer of a named check comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    /// A commit status that a workflow of this repository posts.
    Status,
    /// An Actions job of this repository (`job:NAME`), which GitHub shows as a check run.
    Job,
    /// A whole Actions workflow of this repository (`workflow:NAME`): every job of its run.
    Workflow,
    /// A check as the branch itself requires one, or as `check:NAME` asks for: as GitHub has it,
    /// everything of that name must pass, whoever reports it, and a skipped or neutral one does. A
    /// rule can name the one App whose check runs count.
    Required(Option<u64>),
}
impl Kind {
    /// Whether another App may be the one to report it, whenever it likes.
    pub fn foreign(self) -> bool {
        matches!(self, Kind::Required(app) if app != Some(ACTIONS))
    }
    /// Whether a job of Actions reports it by its own name.
    pub fn a_job(self) -> bool {
        matches!(self, Kind::Job | Kind::Required(None | Some(ACTIONS)))
    }
    /// Whether a job that is not there yet may still report it, while its workflow runs.
    pub fn of_a_job(self) -> bool {
        self != Kind::Workflow && !matches!(self, Kind::Required(Some(app)) if app != ACTIONS)
    }
}
/// The App id of GitHub Actions itself.
const ACTIONS: u64 = 15368;
/// What a commit must pass: one check, or several that must all pass, under one label.
#[derive(Clone)]
pub(super) struct Check {
    pub label: String,
    pub names: Vec<(Kind, String)>,
}
impl Check {
    pub fn new(names: &[&str]) -> Self {
        Self {
            label: names.join(" + "),
            names: names
                .iter()
                .map(|n| match n.split_once(':') {
                    Some(("job", job)) => (Kind::Job, job.to_owned()),
                    Some(("workflow", flow)) => (Kind::Workflow, flow.to_owned()),
                    Some(("check", any)) => (Kind::Required(None), any.to_owned()),
                    _ => (Kind::Status, (*n).to_owned()),
                })
                .collect(),
        }
    }
    /// These checks and every one the branch itself requires, each with the App that must report it
    /// if the rule names one.
    pub fn and_required(mut self, required: &[(String, Option<u64>)]) -> Self {
        for (name, app) in required {
            if !self.names.iter().any(|(_, n)| n == name) {
                let more = if self.label.is_empty() { "" } else { " + " };
                self.label = format!("{}{more}{name}", self.label);
            }
            self.names.push((Kind::Required(*app), name.clone()));
        }
        self
    }
    /// One plain commit status, which is read as GitHub reports it.
    fn plain(&self) -> bool {
        matches!(self.names.as_slice(), [(Kind::Status, _)])
    }
    fn jobs(&self) -> bool {
        self.names.iter().any(|(kind, _)| *kind != Kind::Status)
    }
    /// Whether they ask for a job by the name `name`.
    pub fn job(&self, name: &str) -> bool {
        let mut names = self.names.iter();
        names.any(|(kind, n)| kind.a_job() && n == name)
    }
    /// Whether a whole workflow is among them.
    pub fn flows(&self) -> bool {
        self.names.iter().any(|(kind, _)| *kind == Kind::Workflow)
    }
    /// The names among them that some job or status of a batch has to carry itself, or those of
    /// whole workflows.
    pub fn named(&self, workflows: bool) -> Vec<String> {
        let fits = |kind: &Kind| match kind {
            Kind::Status | Kind::Job => !workflows,
            Kind::Workflow => workflows,
            Kind::Required(_) => false,
        };
        let names = self.names.iter().filter(|(kind, _)| fits(kind));
        names.map(|(_, name)| name.clone()).collect()
    }
}
/// How much a state decides about several checks together: one failure is a failure, and until
/// every check has answered the others still may.
pub(super) fn weight(state: &str) -> u8 {
    match state {
        "SUCCESS" => 0,
        "PENDING" | "EXPECTED" => 2,
        "FAILURE" | "ERROR" => 3,
        _ => 1, // cancelled, skipped, neutral or stale: it proves nothing
    }
}
/// The status that stands for `rows` together: the one that decides, at the time it did.
pub(super) fn together(rows: Vec<Value>) -> Option<Value> {
    rows.into_iter().reduce(|a, b| {
        let key = |r: &Value| weight(string(r, "state").unwrap_or(""));
        let at = |r: &Value| string(r, "createdAt").unwrap_or("").to_owned();
        let later = at(&b) > at(&a);
        match key(&b).cmp(&key(&a)) {
            std::cmp::Ordering::Greater => b,
            std::cmp::Ordering::Less => a,
            // Of several still running, the one that began first says how long this takes.
            _ if (key(&a) == 2) != later => b,
            _ => a,
        }
    })
}
/// Rows about one name without those that say it was skipped, unless they all do: a run that had
/// nothing to do for it has nothing to say where another has.
fn without_skips(mut rows: Vec<Value>) -> Vec<Value> {
    let skipped = |row: &Value| string(row, "state") == Some("SKIPPED");
    if !rows.iter().all(skipped) {
        rows.retain(|row| !skipped(row));
    }
    rows
}
/// The workflow run lit itself is part of, if a workflow runs it.
#[derive(Default)]
pub(super) struct Here {
    pub run: Option<u64>,
    /// The name of its workflow.
    pub workflow: String,
    /// The path of that in the repository, if it runs as the branch has it.
    pub file: String,
    /// The name of its job, as GitHub shows it.
    pub job: String,
    /// The jobs of that run that failed. Of two with one name, the checks of a commit can show only
    /// the later one.
    pub failed: Vec<String>,
    /// What became of the jobs that its own needs, in one word each (`needs.*.result`).
    pub results: String,
}
impl Here {
    /// What the run comes to, going by the jobs that lit's own needs. None if nobody said.
    pub fn result(&self) -> Option<&'static str> {
        let has = |end: &str| self.results.split_whitespace().any(|r| r == end);
        if self.results.trim().is_empty() {
            None
        } else if has("failure") {
            Some("FAILURE")
        } else if has("cancelled") {
            Some("CANCELLED")
        } else {
            Some("SUCCESS")
        }
    }
}
/// Jobs and statuses of a commit: the file of the workflow that each belongs to, or `POSTED` or
/// `OUTSIDE`, and its name.
pub(super) type Ran = BTreeSet<(String, String)>;
/// What has been reported about one commit.
#[derive(Default)]
pub(super) struct Reports {
    /// Its commit statuses.
    pub posted: Vec<Value>,
    /// Its check runs, which Actions jobs and other Apps report.
    pub runs: Vec<Value>,
}
/// What tells of the runs of Actions on a commit, those without a job among them.
macro_rules! suites {
    ($more:literal) => {
        concat!("checkSuites(last:20,filterBy:{appId:15368}){nodes{status conclusion app{slug databaseId} branch{name} workflowRun{url event workflow{name resourcePath}}", $more, "}}")
    };
}
pub(super) use suites;
/// One check run, with the workflow run it is part of.
pub(super) struct Job<'a> {
    pub name: &'a str,
    app: &'a str,
    /// The page of its workflow run, and that run's id; empty and 0 for another App's check.
    pub link: &'a str,
    pub run: u64,
    pub event: &'a str,
    pub workflow: &'a str,
    /// The page of its workflow, which ends in the workflow's file name.
    pub path: &'a str,
    pub row: &'a Value,
    pub suite: &'a Value,
}
impl Job<'_> {
    /// How it ended; None while it waits or runs.
    pub fn end(&self) -> Option<&str> {
        (string(self.row, "status") == Some("COMPLETED"))
            .then(|| string(self.row, "conclusion").unwrap_or("STALE"))
    }
    /// What tells its workflow from the others: two files can give themselves one name.
    fn flow(&self) -> &str {
        if self.path.is_empty() {
            self.workflow
        } else {
            self.path
        }
    }
    /// The file of its workflow.
    pub fn file(&self) -> &str {
        match self.run {
            0 => OUTSIDE,
            _ => self.path.rsplit('/').next().unwrap_or(""),
        }
    }
    /// Whether a condition skipped it, or a job it needs did not pass.
    fn skipped(&self) -> bool {
        self.end() == Some("SKIPPED")
    }
    /// Whether it did its work. One that failed did so too, where its run counts that as no failure.
    pub fn ran(&self) -> bool {
        let fine = string(self.suite, "conclusion") == Some("SUCCESS");
        let end = self.end().map(ended);
        end == Some("SUCCESS") || (end == Some("FAILURE") && fine)
    }
    pub fn began(&self) -> &str {
        string(self.row, "startedAt").unwrap_or("")
    }
    /// Whether it is at work: it has a runner, or another App is on it.
    pub fn works(&self) -> bool {
        string(self.row, "status") == Some("IN_PROGRESS")
    }
    /// Seconds from its start to its end; 0 while it is not over.
    pub fn took(&self) -> u64 {
        let end = self.end().and_then(|_| string(self.row, "completedAt"));
        let took = end.and_then(|end| super::seconds(self.began(), end).ok());
        took.unwrap_or(0).max(0) as u64
    }
    pub fn over(&self) -> &str {
        string(self.row, "completedAt").unwrap_or_else(|| self.began())
    }
    /// A commit status that stands for it.
    pub fn says(&self, state: &str, at: &str) -> Value {
        let page = match self.run {
            0 => string(self.row, "detailsUrl").unwrap_or(""),
            _ => self.link,
        };
        object([
            ("state", state.into()),
            ("createdAt", at.into()),
            ("creator", object([("login", "github-actions".into())])),
            ("targetUrl", page.into()),
        ])
    }
}
/// A check suite without its check runs.
fn about(suite: &Value) -> Result<Value> {
    let mut about = suite.object()?.clone();
    about.remove("checkRuns");
    Ok(Value::Object(about))
}
/// The run of `suite`, which has no job, as one without a name.
fn nameless(suite: &Value, url: &str) -> Result<Value> {
    Ok(object([
        ("name", "".into()),
        ("status", suite.field("status")?.clone()),
        ("conclusion", suite.field("conclusion")?.clone()),
        ("detailsUrl", url.into()),
        ("checkSuite", about(suite)?),
    ]))
}
/// Whether a check says that nothing is wrong, as GitHub reads it on a pull request: a job that had
/// nothing to do and was skipped is as good as one that passed.
pub(super) fn passed(row: &Value) -> bool {
    matches!(
        string(row, "state"),
        Some("SUCCESS" | "SKIPPED" | "NEUTRAL")
    )
}
/// The end of a run as the state of a commit status.
pub(super) fn ended(end: &str) -> &str {
    match end {
        "TIMED_OUT" | "STARTUP_FAILURE" => "FAILURE",
        end => end,
    }
}
pub(super) struct Sources<'a> {
    pub client: &'a Client,
    pub repository: &'a str,
    pub branch: &'a str,
    /// The label of the check every source must pass.
    pub context: &'a str,
    /// That check, and the one a direct landing needs.
    pub checks: &'a [Check],
    /// `--early-boarding`: a batch may take a PR while the required check still runs on it.
    pub early: bool,
    /// PRs whose merge state stayed unknown: this process has waited for them once.
    pub unsettled: RefCell<BTreeSet<u64>>,
    /// PR reads from this pass, kept while nothing lit does could change them (see `generation`).
    pub seen: RefCell<Option<(Generation, Pulled)>>,
}
/// Each PR read, with its ready pin.
pub(super) type Pulled = BTreeMap<u64, (Value, Option<String>)>;
pub(super) type Generation = (u64, u64, u64);
impl Sources<'_> {
    pub fn query(&self, q: &str, vars: Value) -> Result<Value> {
        self.query_as(q, vars, false, false)
    }
    /// Has `ask` ask about `all`, about fewer at once where that is too much for GitHub. It gets some of them,
    /// and whether it could be asked about fewer.
    fn in_parts<T>(
        most: &AtomicUsize,
        all: &[T],
        mut ask: impl FnMut(&[T], bool) -> Result<()>,
    ) -> Result<()> {
        let mut rest = all;
        while !rest.is_empty() {
            let many = most.load(Ordering::Relaxed).clamp(1, rest.len());
            match ask(&rest[..many], many > 1) {
                Err(Error::Operation(e)) if many > 1 && crate::github::too_long(&e) => {
                    most.store(many.div_ceil(2), Ordering::Relaxed);
                }
                done => {
                    done?;
                    rest = &rest[many..];
                }
            }
        }
        Ok(())
    }
    fn query_as(&self, q: &str, vars: Value, parts: bool, gone: bool) -> Result<Value> {
        let data = self
            .client
            .graphql_as(q, vars, parts, gone)
            .map_err(|e| {
                if self.jobs() && e.contains("not accessible") {
                    format!("{e}. Reading Actions jobs needs a token with `checks: read`.")
                } else {
                    e
                }
            })?
            .get("data")
            .cloned()
            .filter(Value::truthy)
            .ok_or("GitHub could not verify intake state")?;
        Ok(data)
    }
    /// Only split on GitHub's required checks for this PR and this queue entry. A retry
    /// with the same name still running (or green) makes the older failure inconclusive.
    pub(super) fn failed_queue_check(
        &self,
        n: u64,
        tip: &str,
        group: &str,
    ) -> Result<Option<String>> {
        let mut after = Value::Null;
        let mut cursors = BTreeSet::new();
        let mut checks = BTreeMap::new();
        loop {
            let data = self.query(
                include_str!("queue-checks.graphql"),
                with(&self.vars(n), "after", after)?,
            )?;
            let pr = data.field("repository")?.field("pullRequest")?;
            let Some(entry) = pr.get("mergeQueueEntry") else {
                return Ok(None);
            };
            let Some(commit) = entry.get("headCommit") else {
                return Ok(None);
            };
            if string(pr, "headRefOid") != Some(tip)
                || string(commit, "oid") != Some(group)
                || entry.get("position").and_then(|p| p.number().ok()) != Some(1)
            {
                return Ok(None);
            }
            let Some(contexts) = commit
                .get("statusCheckRollup")
                .and_then(|s| s.get("contexts"))
            else {
                return Ok(None);
            };
            for row in contexts.field("nodes")?.array()? {
                if row.get("isRequired") != Some(&Value::Bool(true)) {
                    continue;
                }
                let (name, red) = if let Some(name) = string(row, "name") {
                    (
                        name,
                        string(row, "status") == Some("COMPLETED")
                            && string(row, "conclusion") == Some("FAILURE")
                            && row
                                .get("checkSuite")
                                .and_then(|s| s.get("app"))
                                .and_then(|a| string(a, "slug"))
                                == Some("github-actions"),
                    )
                } else if let Some(name) = string(row, "context") {
                    (
                        name,
                        string(row, "state") == Some("FAILURE")
                            && row.get("creator").and_then(|a| string(a, "login"))
                                == Some("github-actions"),
                    )
                } else {
                    continue;
                };
                *checks.entry(name.to_owned()).or_insert(true) &= red;
            }
            let page = contexts.field("pageInfo")?;
            if !page.field("hasNextPage")?.boolean()? {
                break;
            }
            let cursor = page.field("endCursor")?.string()?;
            if !cursors.insert(cursor.to_owned()) {
                return Err("Repeated queue check cursor".into());
            }
            after = cursor.into();
        }
        Ok(checks
            .into_iter()
            .find(|(_, red)| *red)
            .map(|(name, _)| name))
    }

    pub fn vars(&self, n: u64) -> Value {
        let (o, r) = self.repository.split_once('/').unwrap();
        object([("o", o.into()), ("r", r.into()), ("n", n.into())])
    }
    /// Reads each PR and its ready pin. A PR already read in this pass, with nothing pushed, written
    /// or waited through since, is taken from that read instead of asking GitHub again.
    pub fn pull_many(&self, numbers: &[u64]) -> Result<Pulled> {
        let now = super::coordinator::generation();
        if let Some((seen, prs)) = self.seen.borrow().as_ref() {
            if *seen == now && numbers.iter().all(|n| prs.contains_key(n)) {
                return Ok(numbers.iter().map(|n| (*n, prs[n].clone())).collect());
            }
        }
        self.pull_fresh(numbers)
    }
    /// Reads each PR and its ready pin from GitHub now, for a check that must not rest on an
    /// earlier read: admitting a batch and landing a PR on its own.
    pub fn pull_fresh(&self, numbers: &[u64]) -> Result<Pulled> {
        let sources = self.read_many(numbers, "")?;
        let now = super::coordinator::generation();
        // A fresh verification may be the first read after a push. The direct
        // status and the required status should use the same fresh observation.
        let mut seen = self.seen.borrow_mut();
        match seen.as_mut() {
            Some((at, prs)) if *at == now => prs.extend(sources.clone()),
            _ => *seen = Some((now, sources.clone())),
        }
        Ok(sources)
    }
    /// Reads each PR from GitHub now with `extra` fields, waiting for nothing: lit's own queue
    /// decides from one look, and tells the checks apart itself.
    pub fn pull_now(&self, numbers: &[u64], extra: &'static str) -> Result<Pulled> {
        self.read_many(numbers, extra)
    }
    /// Read the active batch PR and its latest removal together. Never reuse
    /// this observation across polls or add a timeline lookup to source PRs.
    /// While GitHub works out whether a batch that passed can merge, it is asked again for a few
    /// seconds, once per process for one that stays unknown.
    pub fn pull_batch(&self, n: u64) -> Result<Value> {
        const HISTORY: &str = " lastRemoval:timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename}}";
        let read = || -> Result<Value> {
            self.read_many(&[n], HISTORY)?
                .remove(&n)
                .map(|(pr, _)| pr)
                .ok_or_else(|| "Missing batch PR".into())
        };
        let mut pr = read()?;
        if self.unsettled.borrow().contains(&n) {
            return Ok(pr);
        }
        for wait in SETTLING {
            if !self.unknown(&pr) {
                return Ok(pr);
            }
            super::coordinator::pause(wait);
            pr = read()?;
        }
        if self.unknown(&pr) {
            self.unsettled.borrow_mut().insert(n);
        }
        Ok(pr)
    }
    /// Whether nothing but GitHub's work on its merge state may hold `pr` back: it is open, not a
    /// draft, and the required status passed on its head.
    fn unknown(&self, pr: &Value) -> bool {
        string(pr, "state") == Some("OPEN")
            && pr.get("isDraft") == Some(&Value::Bool(false))
            && string(pr, "mergeStateStatus") == Some("UNKNOWN")
            && string(pr, "headRefOid")
                .and_then(|head| self.trusted(pr, head))
                .and_then(|s| string(s, "state"))
                == Some("SUCCESS")
    }
    fn read_many(&self, numbers: &[u64], extra: &'static str) -> Result<Pulled> {
        let (owner, name) = self.repository.split_once('/').unwrap();
        let mut seen = BTreeSet::new();
        let numbers = numbers
            .iter()
            .copied()
            .filter(|n| seen.insert(*n))
            .collect::<Vec<_>>();
        if numbers.iter().any(|&n| n == 0 || n >= 1 << 31) {
            return Err(hold("Invalid source PR number"));
        }
        let mut sources = BTreeMap::new();
        // The same newest commit, asked for its check runs too: GraphQL merges the two answers.
        let raw = extra.contains("LitJobs");
        let jobs = if self.jobs() && !raw {
            " commits(last:1){nodes{commit{statusCheckRollup{contexts(first:100){...LitJobs}}}}}"
        } else {
            ""
        };
        Self::in_parts(&PULLS, &numbers, |group, parts| {
            let fields = group.iter().map(|n| {
                format!(
                    "p{n}:pullRequest(number:{n}){{...LitSource{jobs}{extra}}} r{n}:ref(qualifiedName:\"{}\"){{target{{oid}}}}",
                    pin(*n)
                )
            }).collect::<Vec<_>>().join(" ");
            let mut q=format!("query($owner:String!,$repo:String!){{repository(owner:$owner,name:$repo){{{fields}}}}} {}",include_str!("source.graphql").trim_end());
            if raw || !jobs.is_empty() {
                q.push(' ');
                q.push_str(include_str!("jobs.graphql").trim_end());
            }
            let vars = object([("owner", owner.into()), ("repo", name.into())]);
            // GitHub no longer shows what an account opened that it has suspended.
            let data = self.query_as(&q, vars, parts, raw)?;
            let found = data.field("repository")?;
            for &n in group {
                let mut pr = found.field(&format!("p{n}"))?.clone();
                if pr != Value::Null {
                    if pr.field("number")?.number()? != n {
                        return Err(hold("Unexpected source PR in GitHub response"));
                    }
                    let mut threads = pr.field("reviewThreads")?.clone();
                    let head = pr.field("headRefOid")?.clone();
                    let mut cursors = BTreeSet::new();
                    let unresolved = loop {
                        if threads
                            .field("nodes")?
                            .array()?
                            .iter()
                            .any(|r| r.get("isResolved") != Some(&Value::Bool(true)))
                        {
                            break true;
                        }
                        let page = threads.field("pageInfo")?;
                        if !page.field("hasNextPage")?.boolean()? {
                            break false;
                        }
                        let cursor = page.field("endCursor")?.string()?;
                        if !cursors.insert(cursor.to_owned()) {
                            return Err("Invalid GitHub review pagination".into());
                        }
                        let vars = with(&self.vars(n), "after", cursor.into())?;
                        let data=self.query("query($o:String!,$r:String!,$n:Int!,$after:String!){repository(owner:$o,name:$r){pullRequest(number:$n){headRefOid reviewThreads(first:100,after:$after){nodes{isResolved} pageInfo{hasNextPage endCursor}}}}}",vars)?;
                        let next = data.field("repository")?.field("pullRequest")?;
                        if next.get("headRefOid") != Some(&head) {
                            return Err(hold("Source changed while reading its review threads"));
                        }
                        threads = next.field("reviewThreads")?.clone();
                    };
                    let Value::Object(ref mut m) = pr else {
                        return Err("Invalid pull request".into());
                    };
                    m.remove("reviewThreads");
                    m.insert("unresolvedReview".into(), Value::Bool(unresolved));
                    if !raw {
                        self.fold(&mut pr)?;
                    }
                }
                let r = found.field(&format!("r{n}"))?;
                let pin = if r.truthy() {
                    Some(r.field("target")?.field("oid")?.string()?.to_owned())
                } else {
                    None
                };
                sources.insert(n, (pr, pin));
            }
            Ok(())
        })?;
        Ok(sources)
    }
    /// Whether some check is an Actions job. Commit statuses come with every read; the check runs
    /// are asked for only then.
    fn jobs(&self) -> bool {
        self.checks.iter().any(Check::jobs)
    }
    /// Puts the answer of a check that is not one plain commit status among the statuses of the
    /// PR's head, where the rest of lit reads it.
    fn fold(&self, pr: &mut Value) -> Result<()> {
        if self.checks.iter().all(Check::plain) {
            return Ok(());
        }
        let Some(commit) = commit(pr) else {
            return Ok(());
        };
        let rows = self.folded(self.reported(&Value::Object(commit.clone()))?)?;
        commit.remove("statusCheckRollup");
        commit.insert("status".into(), object([("contexts", Value::Array(rows))]));
        Ok(())
    }
    /// What has been reported about a commit as read, with the pages that did not fit.
    pub fn reported(&self, commit: &Value) -> Result<Reports> {
        let posted = commit
            .get("status")
            .and_then(|s| s.get("contexts"))
            .and_then(|c| c.array().ok())
            .unwrap_or_default()
            .to_vec();
        let mut runs = Vec::new();
        let mut cursors = BTreeSet::new();
        let mut page = commit.get("statusCheckRollup").cloned();
        while let Some(contexts) = page.as_ref().and_then(|r| r.get("contexts")) {
            runs.extend_from_slice(contexts.field("nodes")?.array()?);
            let info = contexts.field("pageInfo")?;
            if !info.field("hasNextPage")?.boolean()? {
                break;
            }
            let after = info.field("endCursor")?.string()?;
            if !cursors.insert(after.to_owned()) {
                return Err("Invalid GitHub check pagination".into());
            }
            let q = concat!("query($o:String!,$r:String!,$oid:GitObjectID!,$after:String!){repository(owner:$o,name:$r){object(oid:$oid){... on Commit{statusCheckRollup{contexts(first:100,after:$after){...LitJobs}}}}}} ", include_str!("jobs.graphql"));
            let (o, r) = self.repository.split_once('/').unwrap();
            let vars = object([
                ("o", o.into()),
                ("r", r.into()),
                ("oid", commit.field("oid")?.clone()),
                ("after", after.into()),
            ]);
            page = self
                .query(q, vars)?
                .field("repository")?
                .field("object")?
                .get("statusCheckRollup")
                .cloned();
        }
        if let Some(suites) = commit.get("checkSuites") {
            self.jobless(suites.field("nodes")?.array()?, &mut runs)?;
        }
        Ok(Reports { posted, runs })
    }
    /// Adds those of `suites` that are not over and have no job among `runs`, each as one without a
    /// name. A run that waits for its turn in a concurrency group is like that. What a dispatch started
    /// says nothing about a pull request.
    fn jobless(&self, suites: &[Value], runs: &mut Vec<Value>) -> Result<()> {
        let shown: BTreeSet<_> = self.jobs_of(runs).iter().map(|j| j.run).collect();
        for suite in suites {
            let Some(run) = suite.get("workflowRun") else {
                continue;
            };
            let url = string(run, "url").unwrap_or("");
            let id = run_id(self.repository, url).and_then(|id| id.parse().ok());
            let over = string(suite, "status") == Some("COMPLETED");
            let known = id.is_none_or(|id: u64| shown.contains(&id));
            if !over && !known && string(run, "event") != Some("workflow_dispatch") {
                runs.push(nameless(suite, url)?);
            }
        }
        Ok(())
    }
    /// The statuses of a commit with one row for each check that is not one plain commit status:
    /// what its names say together. Nothing else may carry that row's label.
    fn folded(&self, reports: Reports) -> Result<Vec<Value>> {
        let made: Vec<_> = self.checks.iter().filter(|c| !c.plain()).collect();
        let mut rows = Vec::new();
        for check in &made {
            if let Some(row) = self.says(check, &reports) {
                rows.push(with(&row, "context", check.label.as_str().into())?);
            }
        }
        rows.extend(
            reports
                .posted
                .into_iter()
                .filter(|s| !made.iter().any(|c| string(s, "context") == Some(&c.label))),
        );
        Ok(rows)
    }
    /// What `check` says about a commit, as one commit status; None until all its names have
    /// reported, unless one already failed.
    pub fn says(&self, check: &Check, reports: &Reports) -> Option<Value> {
        self.sum(check, reports, None)
    }
    /// The same for a commit on which nothing has run since `at`: a workflow without a run there
    /// was not meant to have one, and is as good as skipped.
    pub fn says_at_rest(&self, check: &Check, reports: &Reports, at: &str) -> Option<Value> {
        self.sum(check, reports, Some(at))
    }
    fn sum(&self, check: &Check, reports: &Reports, rest: Option<&str>) -> Option<Value> {
        let absent = |kind: &Kind| {
            let at = rest.filter(|_| *kind == Kind::Workflow)?;
            let skipped = ("state", "SKIPPED".into());
            Some(object([skipped, ("createdAt", at.into())]))
        };
        let found: Vec<_> = check
            .names
            .iter()
            .map(|(kind, name)| self.answer(*kind, name, reports).or_else(|| absent(kind)))
            .collect();
        let complete = found.iter().all(Option::is_some);
        let row = together(found.into_iter().flatten().collect())?;
        (complete || weight(string(&row, "state").unwrap_or("")) == 3).then_some(row)
    }
    /// What the check `name` says about a commit, as a commit status.
    pub fn answer(&self, kind: Kind, name: &str, reports: &Reports) -> Option<Value> {
        let posted = reports
            .posted
            .iter()
            .filter(|s| string(s, "context") == Some(name));
        let mut rows: Vec<Value> = match kind {
            Kind::Status => posted
                .filter(|s| self.ours(s, name))
                .take(1)
                .cloned()
                .collect(),
            Kind::Job | Kind::Workflow => self.newest(&reports.runs, kind, name),
            Kind::Required(app) => posted
                // Only Actions' own statuses show who posted them as the rule means it.
                .filter(|s| {
                    app != Some(ACTIONS)
                        || s.get("creator").and_then(|c| string(c, "login"))
                            == Some("github-actions")
                })
                .cloned()
                .chain(self.newest(&reports.runs, kind, name))
                .collect(),
        };
        if matches!(kind, Kind::Required(_)) {
            for row in &mut rows {
                if matches!(string(row, "state"), Some("SKIPPED" | "NEUTRAL")) {
                    *row = with(row, "state", "SUCCESS".into()).ok()?;
                }
            }
        }
        together(without_skips(rows))
    }
    /// The check runs that say something about a pull request or a batch. A push of lit's own refs
    /// can start a workflow on a commit they point at: that one says nothing, unless it is the branch
    /// of a batch.
    pub fn jobs_of<'v>(&self, runs: &'v [Value]) -> Vec<Job<'v>> {
        const NONE: &Value = &Value::Null;
        runs.iter()
            .filter_map(|row| {
                let suite = row.get("checkSuite").unwrap_or(NONE);
                let own_ref = suite
                    .get("branch")
                    .and_then(|b| string(b, "name"))
                    .is_some_and(|b| b.starts_with("lit/") && !b.starts_with("lit/flight/"));
                let flow = suite.get("workflowRun").unwrap_or(NONE);
                let event = string(flow, "event").unwrap_or("");
                let app = suite.get("app").and_then(|a| string(a, "slug"));
                let link = string(row, "detailsUrl")
                    .and_then(|u| u.split("/job/").next())
                    .filter(|u| {
                        app == Some("github-actions") && run_id(self.repository, u).is_some()
                    });
                let workflow = flow.get("workflow").unwrap_or(NONE);
                (!own_ref || event == "workflow_dispatch").then_some(Job {
                    name: string(row, "name").unwrap_or(""),
                    app: app.unwrap_or(""),
                    link: link.unwrap_or(""),
                    run: link
                        .and_then(|l| run_id(self.repository, l)?.parse().ok())
                        .unwrap_or(0),
                    event,
                    workflow: string(workflow, "name").unwrap_or(""),
                    path: string(workflow, "resourcePath").unwrap_or(""),
                    row,
                    suite,
                })
            })
            .collect()
    }
    /// Whether the check `name` rests on `job`.
    pub fn counts(&self, job: &Job, kind: Kind, name: &str) -> bool {
        match kind {
            Kind::Status => false,
            Kind::Job => job.name == name && job.run > 0,
            Kind::Workflow => job.workflow == name && job.run > 0,
            Kind::Required(app) => {
                let id = job
                    .suite
                    .get("app")
                    .and_then(|a| a.get("databaseId")?.number().ok());
                job.name == name && (app.is_none() || app == id)
            }
        }
    }
    /// The answers for `name` among `runs`, as commit statuses: what each workflow says that has
    /// one, for each event. It can run more than once on a commit, and its newest run counts. A job
    /// that one skipped was not tested by it, though: for that job the run before still counts.
    fn newest(&self, runs: &[Value], kind: Kind, name: &str) -> Vec<Value> {
        let jobs = self.jobs_of(runs);
        let mut flows = BTreeMap::<_, BTreeMap<_, Vec<&Job>>>::new();
        for job in jobs.iter().filter(|j| self.counts(j, kind, name)) {
            // Another App's check is no part of a run: it stands for itself.
            let at = match job.run {
                0 => string(job.row, "startedAt").unwrap_or(""),
                _ => "",
            };
            let flow = flows.entry((job.app, job.flow(), job.event)).or_default();
            flow.entry((job.run, at)).or_default().push(job);
        }
        let mut found = Vec::new();
        for flow in flows.values() {
            let (mut rows, mut ran) = (Vec::new(), BTreeSet::new());
            for run in flow.values().rev() {
                let mut more = run.clone();
                more.retain(|j| !j.skipped() && !ran.contains(j.name));
                // A job can be allowed to fail, which only its run says, once that is over.
                let end = string(run[0].suite, "conclusion");
                let whole = kind == Kind::Workflow && matches!(end, None | Some("SUCCESS"));
                let row = if !rows.is_empty() && whole {
                    self.says_run(&more)
                } else if !rows.is_empty() {
                    self.says_jobs(&more, &jobs)
                } else if kind == Kind::Workflow {
                    self.says_run(run)
                } else {
                    self.says_jobs(run, &jobs)
                };
                let Some(row) = row else { continue };
                let state = weight(string(&row, "state").unwrap_or(""));
                if state == 1 && !rows.is_empty() {
                    continue; // it was cancelled: nothing came of it
                }
                ran.extend(more.iter().map(|j| j.name));
                rows.push(row);
                if state == 2 || !run.iter().any(|j| j.skipped()) {
                    break;
                }
            }
            // A newest run that did nothing, as far as this goes, takes back nothing.
            if rows.len() > 1 && weight(string(&rows[0], "state").unwrap_or("")) == 1 {
                rows.remove(0);
            }
            found.append(&mut rows);
        }
        found
    }
    /// What a whole run says, as a commit status. Each of its jobs tells of all of it, in which two
    /// can have one name.
    fn says_run(&self, run: &[&Job]) -> Option<Value> {
        let suite = run.first()?.suite;
        Some(
            match (string(suite, "status"), string(suite, "conclusion")) {
                (Some("COMPLETED"), Some(end)) => {
                    let at = run.iter().map(|j| j.over()).max()?;
                    run[0].says(ended(end), at)
                }
                _ => {
                    let known = run.iter().map(|j| j.began()).filter(|at| !at.is_empty());
                    run[0].says("PENDING", known.min().unwrap_or(""))
                }
            },
        )
    }
    /// What some jobs of one run say together, as a commit status.
    fn says_jobs(&self, some: &[&Job], jobs: &[Job]) -> Option<Value> {
        let says = |job: &&Job| match job.end() {
            Some("SKIPPED") => job.says(self.why_skipped(job, jobs), job.over()),
            Some(end) => job.says(ended(end), job.over()),
            // `EXPECTED`: it has not started.
            None if string(job.row, "status") != Some("IN_PROGRESS") => {
                job.says("EXPECTED", job.began())
            }
            None => job.says("PENDING", job.began()),
        };
        together(without_skips(some.iter().map(says).collect()))
    }
    /// What a skipped job stands for: nothing was wrong, unless another job of that run failed or
    /// was cancelled, which is when Actions skips the jobs that need it. One that failed can have been
    /// allowed to, which only the run itself says, once it is over.
    fn why_skipped(&self, job: &Job, jobs: &[Job]) -> &'static str {
        let ends = jobs.iter().filter(|j| job.run > 0 && j.run == job.run);
        let ends: Vec<_> = ends.filter_map(Job::end).map(ended).collect();
        let bad = ["FAILURE", "CANCELLED"].into_iter();
        let bad = { bad }.find(|bad| ends.contains(bad));
        match (string(job.suite, "status"), string(job.suite, "conclusion")) {
            (Some("COMPLETED"), Some("SUCCESS")) => "SKIPPED",
            (Some("COMPLETED"), _) => bad.unwrap_or("SKIPPED"),
            _ => bad.map_or("SKIPPED", |_| "PENDING"),
        }
    }
    /// What really ran for `check` on a commit, without finding fault: jobs, statuses that workflows
    /// of this repository posted, and checks of other Apps. A job that a condition skipped is not
    /// among them, nor is a check that says it had nothing to do.
    pub fn ran(&self, check: &Check, reports: &Reports) -> Ran {
        let all = self.jobs_of(&reports.runs);
        let jobs = all.iter().filter(|j| self.asks(check, j) && j.ran());
        let mut found: Ran = jobs
            .filter(|j| !Self::replaced(j, &all))
            .map(|j| (j.file().to_owned(), j.name.to_owned()))
            .collect();
        for (kind, name) in &check.names {
            let status = matches!(kind, Kind::Status | Kind::Required(_));
            if status && self.posted(name, reports) {
                found.insert((POSTED.to_owned(), name.clone()));
            }
        }
        found
    }
    /// Whether the newest run of its workflow for the same event has no such job any more, which is over
    /// and did something. It can have skipped it: then the run before still says how that went.
    pub fn replaced(job: &Job, all: &[Job]) -> bool {
        let same = |j: &&Job| j.run > 0 && (j.flow(), j.event) == (job.flow(), job.event);
        let runs = all.iter().filter(same);
        let last = runs.clone().filter(|j| !j.skipped()).map(|j| j.run).max();
        let mut last = runs.filter(|j| Some(j.run) == last).peekable();
        let over = |j: &&Job| string(j.suite, "status") == Some("COMPLETED");
        // A matrix that it skipped shows there as one job.
        let same = |j: &Job| {
            j.name == job.name || (j.skipped() && crate::workflow::stood_for(j.name, job.name))
        };
        job.run > 0 && last.peek().is_some_and(over) && !last.any(same)
    }
    /// Whether `name` is no part any more of what runs for a commit.
    pub fn outdated(&self, name: &str, reports: &Reports) -> bool {
        let all = self.jobs_of(&reports.runs);
        let mut its = all.iter().filter(|j| j.name == name).peekable();
        its.peek().is_some() && its.all(|j| Self::replaced(j, &all))
    }
    /// Whether a job behind `check` failed or was cancelled in any run on a commit, even if a newer one
    /// passed it: that one can have been for another branch.
    pub fn fell(&self, check: &Check, reports: &Reports) -> bool {
        let jobs = self.jobs_of(&reports.runs);
        let bad = jobs.iter().filter(|j| self.asks(check, j) && !j.ran());
        let mut ends = bad.filter_map(Job::end);
        ends.any(|end| ended(end) == "FAILURE" || end == "CANCELLED")
    }
    pub fn asks(&self, check: &Check, job: &Job) -> bool {
        let mut names = check.names.iter();
        names.any(|(kind, name)| self.counts(job, *kind, name))
    }
    /// The jobs and checks behind `check` that did not really run on a commit.
    pub fn spared(&self, check: &Check, reports: &Reports) -> Ran {
        let ran = self.ran(check, reports);
        let jobs = self.jobs_of(&reports.runs).into_iter();
        jobs.filter(|j| self.asks(check, j))
            .map(|j| (j.file().to_owned(), j.name.to_owned()))
            .filter(|job| !ran.contains(job))
            .collect()
    }
    /// Whether a workflow of this repository posted `name` as a passed commit status.
    fn posted(&self, name: &str, reports: &Reports) -> bool {
        reports
            .posted
            .iter()
            .any(|s| self.ours(s, name) && string(s, "state") == Some("SUCCESS"))
    }
    /// What to try when `check` says nothing about a commit: a plain name is a commit status, which
    /// a job of that name is not, and only what this repository's own workflows say counts.
    pub fn hint(&self, check: &Check, reports: &Reports) -> String {
        let jobs = self.jobs_of(&reports.runs);
        let missing = self.missing(check, reports).into_iter();
        let mut hints = missing.filter_map(|(kind, name)| {
            let job = jobs.iter().any(|j| j.run > 0 && j.name == name);
            let any = || self.answer(Kind::Required(None), name, reports);
            // GitHub's page shows a job behind its workflow, and with the event.
            let plain = name.strip_suffix(')').and_then(|n| n.rsplit_once(" ("));
            let shown = [Some(name.as_str()), plain.map(|(n, _)| n)];
            let page = |j: &&Job| shown.contains(&Some(&format!("{} / {}", j.workflow, j.name)));
            let page = jobs.iter().filter(|j| j.run > 0).find(page);
            match kind {
                Kind::Status | Kind::Job if !job && page.is_some() => page.map(|j| format!(". GitHub's page shows the job `{}` of the workflow `{}` by that name: call it `job:{}`, or `workflow:{}` for all of that workflow", j.name, j.workflow, j.name, j.workflow)),
                Kind::Status if job => Some(format!(". An Actions job has that name: call it `job:{name}`")),
                Kind::Status | Kind::Job if any().is_some() => Some(format!(". Something other than a workflow of this repository reported that name: call it `check:{name}`")),
                _ => None,
            }
        });
        hints.next().unwrap_or_default()
    }
    /// The names of `check` that nothing has reported on a commit.
    pub fn missing<'c>(&self, check: &'c Check, reports: &Reports) -> Vec<&'c (Kind, String)> {
        let silent = |(kind, name): &&(Kind, String)| self.answer(*kind, name, reports).is_none();
        check.names.iter().filter(silent).collect()
    }
    /// The same in words, as `--context` writes them: "`a` and `job:b` have".
    pub fn silent(&self, check: &Check, reports: &Reports) -> String {
        let mut names: Vec<(&str, String)> = Vec::new();
        for (kind, name) in self.missing(check, reports) {
            // The branch can require by its name what `--context` asks for as a job.
            if !names.iter().any(|(n, _)| n == name) {
                let front = match kind {
                    Kind::Job => "job:",
                    Kind::Workflow => "workflow:",
                    _ => "",
                };
                names.push((name, format!("`{front}{name}`")));
            }
        }
        let verb = if names.len() < 2 { "has" } else { "have" };
        let names: Vec<_> = names.into_iter().map(|(_, shown)| shown).collect();
        format!("{} {verb}", names.join(" and "))
    }
    /// A job or workflow on a commit that is not over yet. A job that waits for others only shows
    /// once they are done, so its run says more than its absence.
    pub fn open(&self, reports: &Reports) -> Option<String> {
        self.open_of(reports, |_| true)
    }
    /// The same of those that are what `is` says.
    pub fn open_of(&self, reports: &Reports, is: impl Fn(&Job) -> bool) -> Option<String> {
        let mut jobs = self.jobs_of(&reports.runs);
        jobs.retain(|j| j.run > 0 && is(j));
        let goes = |j: &&Job| string(j.suite, "status") != Some("COMPLETED");
        let job = jobs
            .iter()
            .find(|j| j.end().is_none() && !j.name.is_empty());
        let name = job.map(|j| j.name);
        name.or_else(|| jobs.iter().find(goes).map(|j| j.workflow))
            .map(str::to_owned)
    }
    /// Leaves out the runs of lit's own workflow, known by its `file` or its `name`. They say
    /// nothing about a pull request: the jobs that test a batch are skipped there, whatever check
    /// they have the name of. A check that a step made itself is no job, and GitHub puts it to any run on
    /// that commit.
    pub fn leave_out(&self, reports: &mut Reports, file: Option<&str>, name: &str) {
        let end = file.map(|file| format!("/actions/workflows/{file}"));
        reports.runs.retain(|row| {
            let jobs = self.jobs_of(std::slice::from_ref(row));
            !{ jobs.iter() }.any(|job| {
                job.run > 0
                    && match &end {
                        Some(end) => job.path.ends_with(end),
                        None => !name.is_empty() && job.workflow == name,
                    }
            })
        });
    }
    /// What has been reported about each commit. `started`: read the runs that a dispatch started
    /// on it, which GitHub leaves out of a commit's rollup of checks. `foreign`: what other Apps report
    /// counts too.
    pub fn reports(
        &self,
        commits: &[&str],
        started: bool,
        foreign: bool,
    ) -> Result<BTreeMap<String, Reports>> {
        const SUITES: &str = suites!(" id checkRuns(first:100,filterBy:{checkType:LATEST}){pageInfo{hasNextPage endCursor} nodes{name status conclusion startedAt completedAt detailsUrl}}");
        let mut found = BTreeMap::new();
        if commits.iter().any(|c| !oid(c)) {
            return Err(hold("Expected full commit IDs"));
        }
        let rollup = foreign || !started;
        let runs = [
            if started { SUITES } else { suites!("") },
            if rollup {
                "statusCheckRollup{contexts(first:100){...LitJobs}}"
            } else {
                ""
            },
        ];
        let runs = runs.join(" ");
        let (owner, name) = self.repository.split_once('/').unwrap();
        Self::in_parts(&TESTS, commits, |commits, parts| {
            let fields = commits
            .iter()
            .enumerate()
            .map(|(i, c)| {
                format!("c{i}:object(oid:\"{c}\"){{... on Commit{{oid status{{contexts{{context state createdAt creator{{login}} targetUrl}}}} {runs}}}}}")
            })
            .collect::<Vec<_>>()
            .join(" ");
            let mut q = format!(
            "query($owner:String!,$repo:String!){{repository(owner:$owner,name:$repo){{{fields}}}}}"
        );
            if rollup {
                q.push(' ');
                q.push_str(include_str!("jobs.graphql").trim_end());
            }
            let vars = object([("owner", owner.into()), ("repo", name.into())]);
            let data = self.query_as(&q, vars, parts, false)?;
            for (i, c) in commits.iter().enumerate() {
                let commit = data.field("repository")?.get(&format!("c{i}"));
                let Some(commit) = commit.filter(|v| v.truthy()) else {
                    found.insert((*c).to_owned(), Reports::default());
                    continue;
                };
                let mut reports = self.reported(commit)?;
                if let Some(suites) = commit.get("checkSuites").filter(|_| started) {
                    // They have all that Actions ran.
                    let app =
                        |row: &Value| Some(row.get("checkSuite")?.get("app")?.get("slug")?.clone());
                    let actions = Some(Value::from("github-actions"));
                    reports.runs.retain(|row| app(row) != actions);
                    for suite in suites.field("nodes")?.array()? {
                        self.unfold(suite, &mut reports.runs)?;
                    }
                }
                found.insert((*c).to_owned(), reports);
            }
            Ok(())
        })?;
        Ok(found)
    }
    /// The check runs of one suite in the shape a rollup gives them. A run that has no jobs yet, or
    /// that could not start, still shows as one.
    fn unfold(&self, suite: &Value, runs: &mut Vec<Value>) -> Result<()> {
        let mut page = suite.field("checkRuns")?.clone();
        let about = about(suite)?;
        let mut any = false;
        let mut cursors = BTreeSet::new();
        loop {
            for run in page.field("nodes")?.array()? {
                any = true;
                runs.push(with(run, "checkSuite", about.clone())?);
            }
            let info = page.field("pageInfo")?;
            if !info.field("hasNextPage")?.boolean()? {
                break;
            }
            let after = info.field("endCursor")?.string()?.to_owned();
            if !cursors.insert(after.clone()) {
                return Err("Invalid GitHub check pagination".into());
            }
            let q = "query($id:ID!,$after:String!){node(id:$id){... on CheckSuite{checkRuns(first:100,after:$after,filterBy:{checkType:LATEST}){pageInfo{hasNextPage endCursor} nodes{name status conclusion startedAt completedAt detailsUrl}}}}}";
            let vars = object([
                ("id", suite.field("id")?.clone()),
                ("after", after.as_str().into()),
            ]);
            page = self
                .query(q, vars)?
                .field("node")?
                .field("checkRuns")?
                .clone();
        }
        let url = suite.get("workflowRun").and_then(|r| string(r, "url"));
        if let (false, Some(url)) = (any, url) {
            runs.push(nameless(suite, url)?);
        }
        Ok(())
    }
    pub fn pull(&self, n: u64) -> Result<(Value, Option<String>)> {
        self.pull_many(&[n])?
            .remove(&n)
            .ok_or_else(|| "Missing source PR".into())
    }
    pub fn trusted<'a>(&self, pr: &'a Value, head: &str) -> Option<&'a Value> {
        self.status(pr, head, self.context)
    }
    /// The status `context` that this repository's own workflow set on the PR's exact head.
    pub fn status<'a>(&self, pr: &'a Value, head: &str, context: &str) -> Option<&'a Value> {
        let commit = pr
            .get("commits")?
            .get("nodes")?
            .array()
            .ok()?
            .last()?
            .get("commit")?;
        if string(commit, "oid") != Some(head) {
            return None;
        }
        commit
            .get("status")?
            .get("contexts")?
            .array()
            .ok()?
            .iter()
            .find(|s| self.ours(s, context))
    }
    /// Whether a commit status is `context`, posted by a workflow run of this repository.
    pub fn ours(&self, status: &Value, context: &str) -> bool {
        string(status, "context") == Some(context)
            && status.get("creator").and_then(|c| string(c, "login")) == Some("github-actions")
            && string(status, "targetUrl")
                .and_then(|u| run_id(self.repository, u))
                .is_some()
    }
    /// Whether lit itself waits for the check `name`: a commit status, or a job of the workflow `flow`.
    pub fn asks_for(&self, name: &str, flow: Option<&str>) -> bool {
        let mut names = self.checks.iter().flat_map(|c| &c.names);
        names.any(|(kind, n)| match kind {
            Kind::Status => flow.is_none() && n == name,
            Kind::Job => flow.is_some() && n == name,
            Kind::Workflow => flow == Some(n.as_str()),
            Kind::Required(_) => n == name,
        })
    }
    /// What keeps a PR out of any batch, whatever its checks say.
    pub fn barred(&self, pr: &Value, head: &str) -> Result<Option<&'static str>> {
        Ok(Some(
            if !pr.truthy()
                || string(pr, "state") != Some("OPEN")
                || pr.field("isDraft")?.boolean()?
                || string(pr, "baseRefName") != Some(self.branch)
            {
                "source is closed, draft, missing, or retargeted"
            } else if pr
                .get("headRepository")
                .and_then(|v| string(v, "nameWithOwner"))
                != Some(self.repository)
                || pr.field("isCrossRepository")?.boolean()?
            {
                "source is from another repository"
            } else if reserved(pr.field("headRefName")?.string()?)
                || string(pr, "headRefOid") != Some(head)
            {
                "source revision changed or is an intake branch"
            } else if pr.field("unresolvedReview")?.boolean()? {
                "source has unresolved review threads"
            } else if pr.field("isInMergeQueue")?.boolean()?
                || pr.field("autoMergeRequest")?.truthy()
            {
                "source already has an individual merge request"
            } else {
                return Ok(None);
            },
        ))
    }
    pub fn eligibility(&self, pr: &Value, head: &str) -> Result<Option<String>> {
        let reason = if let Some(reason) = self.barred(pr, head)? {
            reason
        } else if !approved(pr)? || string(pr, "mergeStateStatus") != Some("CLEAN") {
            let state = pr.field("mergeStateStatus")?.string()?;
            // GitHub's page offers to merge that one.
            let why = match state {
                "UNSTABLE" => {
                    ": a check that the branch does not require has failed or is not over yet"
                }
                _ => "",
            };
            return Ok(Some(format!(
                "source review or branch requirements are incomplete ({state}{why})"
            )));
        } else {
            match self.trusted(pr, head).and_then(|s| string(s, "state")) {
                Some("SUCCESS") => return Ok(None),
                Some(end) if weight(end) == 1 => {
                    return Ok(Some(format!(
                        "{} was {} on the pinned commit, which proves nothing; it must pass",
                        self.context,
                        end.to_ascii_lowercase().replace('_', " ")
                    )))
                }
                None if self.checks.first().is_some_and(Check::plain) => return Ok(Some(format!(
                    "required status is missing or unsuccessful on the pinned commit: no workflow of this repository posted the commit status `{}` there, and a job of that name is none (ask for one as `job:NAME`)",
                    self.context
                ))),
                _ => "required status is missing or unsuccessful on the pinned commit",
            }
        };
        Ok(Some(reason.into()))
    }
    /// True when `reason` (from `eligibility`) is all that keeps this PR from a batch, its merge
    /// state is BLOCKED or UNSTABLE (not DIRTY or BEHIND) and its required check began running
    /// under an hour before `now` and has not failed: soon it may be ready.
    pub fn awaiting_check(&self, pr: &Value, head: &str, reason: &str, now: &str) -> Result<bool> {
        if !reason.starts_with("source review or branch requirements are incomplete")
            || !matches!(string(pr, "mergeStateStatus"), Some("BLOCKED" | "UNSTABLE"))
            || !approved(pr)?
        {
            return Ok(false);
        }
        let Some(status) = self.trusted(pr, head) else {
            return Ok(false);
        };
        Ok(
            matches!(string(status, "state"), Some("PENDING" | "EXPECTED"))
                && string(status, "createdAt")
                    .and_then(|t| seconds(t, now).ok())
                    .is_some_and(|age| (0..PENDING_FRESH).contains(&age)),
        )
    }
    /// Whether a batch may take this PR although `reason` speaks against it: its required check is
    /// still running, and the batch lands only once that has passed too.
    pub fn boards(&self, pr: &Value, head: &str, reason: &str) -> Result<bool> {
        Ok(self.early && self.awaiting_check(pr, head, reason, &super::now()?)?)
    }
    /// `sources` after reading again those only GitHub's recomputation may hold back: open, not a
    /// draft, merge state UNKNOWN and the required status passed on the head. A check still running
    /// is never waited for: a push starts a pass too, and the pushed PR reads UNKNOWN then. What is
    /// still UNKNOWN after the last read is returned as it is.
    pub fn settle(&self, sources: Pulled) -> Result<Pulled> {
        self.settle_with(sources, |numbers| {
            super::coordinator::pause(SETTLE_PAUSE);
            self.pull_fresh(numbers)
        })
    }
    fn settle_with(
        &self,
        mut sources: Pulled,
        mut reread: impl FnMut(&[u64]) -> Result<Pulled>,
    ) -> Result<Pulled> {
        for _ in 0..SETTLE_READS {
            let unknown: Vec<u64> = sources
                .iter()
                .filter(|(_, (pr, _))| self.unknown(pr))
                .map(|(n, _)| *n)
                .collect();
            if unknown.is_empty() {
                break;
            }
            let named = unknown.iter().map(|n| format!("#{n}")).collect::<Vec<_>>();
            println!(
                "GitHub is still working out whether {} can merge; reading them again in {SETTLE_PAUSE}s.",
                named.join(", ")
            );
            sources.extend(reread(&unknown)?);
        }
        Ok(sources)
    }
    /// When each member's required check passed. An error when one may not land.
    pub fn verify(&self, members: &[Member]) -> Result<Value> {
        let (green, running) = self.aboard(members)?;
        match running.first() {
            Some(n) => Err(hold(format!(
                "#{n}: {} is still running on the pinned commit",
                self.context
            ))),
            None => Ok(green),
        }
    }
    /// When the required check passed on each member of a batch, and the members on which it still
    /// runs. An error when one may not be in a batch at all.
    pub fn aboard(&self, members: &[Member]) -> Result<(Value, Vec<u64>)> {
        if members.is_empty() {
            return Err(hold("A batch needs at least one pinned source"));
        }
        let sources = self.pull_fresh(&members.iter().map(|(n, _)| *n).collect::<Vec<_>>())?;
        let mut times = Map::new();
        let mut running = Vec::new();
        for (n, head) in members {
            let (pr, pin) = &sources[n];
            if pin.as_ref() != Some(head) {
                return Err(hold(format!("#{n} readiness was withdrawn or replaced")));
            }
            if let Some(reason) = self.eligibility(pr, head)? {
                if self.boards(pr, head, &reason)? {
                    running.push(*n);
                    continue;
                }
                return Err(hold(format!("#{n}: {reason}")));
            }
            times.insert(
                n.to_string(),
                self.trusted(pr, head).unwrap().field("createdAt")?.clone(),
            );
        }
        Ok((Value::Object(times), running))
    }
    pub fn timeline(&self, n: u64, kind: &str, fields: &str) -> Result<Vec<Value>> {
        let q=format!("query($o:String!,$r:String!,$n:Int!){{repository(owner:$o,name:$r){{pullRequest(number:$n){{timelineItems(last:1,itemTypes:[{kind}]){{nodes{{{fields}}}}}}}}}}}");
        Ok(self
            .query(&q, self.vars(n))?
            .field("repository")?
            .field("pullRequest")?
            .field("timelineItems")?
            .field("nodes")?
            .array()?
            .to_vec())
    }
}
/// The PR's newest commit, as read.
pub(super) fn commit(pr: &mut Value) -> Option<&mut Map> {
    fn inner<'v>(v: &'v mut Value, key: &str) -> Option<&'v mut Value> {
        match v {
            Value::Object(m) => m.get_mut(key),
            _ => None,
        }
    }
    let Value::Array(nodes) = inner(inner(pr, "commits")?, "nodes")? else {
        return None;
    };
    match inner(nodes.last_mut()?, "commit")? {
        Value::Object(commit) => Some(commit),
        _ => None,
    }
}
pub(super) fn approved(pr: &Value) -> Result<bool> {
    Ok(matches!(pr.field("reviewDecision")?, Value::Null)
        || string(pr, "reviewDecision") == Some("APPROVED"))
}

pub(super) fn manifest(repo: &Repo, name: &str, head: &str, target: &str) -> Result<Vec<Member>> {
    let (base, tip) = name
        .strip_prefix(PREFIX)
        .and_then(|s| s.split_once('/'))
        .filter(|(b, t)| oid(b) && oid(t) && *t == head)
        .ok_or_else(|| hold("Batch name does not identify its exact commit"))?;
    if !oid(target) || !repo.ancestor(base, target)? {
        return Err(hold("Batch base is not an ancestor of target"));
    }
    let history = repo.text(
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            "--parents",
            &format!("{base}..{tip}"),
        ],
        None,
    )?;
    let mut parent = base;
    let mut chain = Vec::new();
    for row in history.lines() {
        let f: Vec<_> = row.split_whitespace().collect();
        let [id, left, right] = f.as_slice() else {
            return Err(hold(
                "Batch history is not a continuous chain of source merges",
            ));
        };
        if *left != parent {
            return Err(hold(
                "Batch history is not a continuous chain of source merges",
            ));
        }
        parent = id;
        chain.push((*id, *left, *right));
    }
    if chain.is_empty() || parent != head {
        return Err(hold("Empty or incomplete batch"));
    }
    let mut members = Vec::new();
    let mut seen = BTreeSet::new();
    for group in chain.chunks(128) {
        let ids = group
            .iter()
            .map(|(id, _, _)| id.to_string())
            .collect::<Vec<_>>();
        let commits = crate::merge_tree::objects(repo, &ids, "commit")?;
        let pairs = group
            .iter()
            .map(|(_, a, b)| format!("{a} {b}\n"))
            .collect::<String>();
        let data = repo.bytes(
            &[
                "merge-tree",
                "--stdin",
                "-z",
                "--no-messages",
                "--name-only",
            ],
            Some(pairs.as_bytes()),
        )?;
        let mut rest = data.as_slice();
        for ((_, _, source), commit) in group.iter().zip(commits) {
            let end = rest
                .windows(2)
                .position(|s| s == b"\0\0")
                .ok_or_else(|| hold("Incomplete Git merge verification"))?;
            let merged = &rest[..end];
            rest = &rest[end + 2..];
            let split = commit
                .windows(2)
                .position(|s| s == b"\n\n")
                .ok_or_else(|| hold("Invalid batch commit"))?;
            let tree = commit[..split]
                .split(|b| *b == b'\n')
                .next()
                .unwrap_or_default()
                .strip_prefix(b"tree ")
                .and_then(|b| std::str::from_utf8(b).ok())
                .filter(|s| oid(s))
                .ok_or_else(|| hold("Invalid batch commit"))?;
            if commit.contains(&0) {
                return Err(hold("Invalid batch commit"));
            }
            let msg = std::str::from_utf8(&commit[split + 2..])
                .map_err(|_| hold("Invalid batch commit"))?
                .trim_end_matches('\n');
            let mut lines = msg.split('\n');
            let id = lines
                .next()
                .and_then(|s| s.strip_prefix("Batch PR #"))
                .unwrap_or("");
            let n = id
                .parse::<u64>()
                .ok()
                .filter(|_| id.bytes().all(|b| b.is_ascii_digit()));
            if n.is_none()
                || lines.next() != Some("")
                || lines.next() != Some(&format!("Pull-Request: #{id}"))
                || !lines
                    .next()
                    .and_then(|s| s.strip_prefix("PR-Author: "))
                    .is_some_and(|s| !s.is_empty())
                || lines.next() != Some(&format!("PR-Head: {source}"))
                || lines.next().is_some()
                || !seen.insert(n.unwrap())
            {
                return Err(hold("Batch commit does not identify a unique source PR"));
            }
            let n = n.unwrap();
            if merged != format!("1\0{tree}").as_bytes() {
                return Err(Error::Resolution(n));
            }
            members.push((n, source.to_string()));
        }
        if !rest.is_empty() {
            return Err(hold("Incomplete Git merge verification"));
        }
    }
    Ok(members)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::slice::from_ref;
    pub(in crate::intake) fn run(
        name: &str,
        status: &str,
        end: &str,
        at: &str,
        event: &str,
    ) -> String {
        format!(
            r#"{{"name":"{name}","status":"{status}","conclusion":{end},"startedAt":"2023-11-14T22:{at}:00Z",
            "completedAt":"2023-11-14T22:{at}:30Z","detailsUrl":"https://github.com/o/r/actions/runs/7{at}/job/9",
            "checkSuite":{{"status":"{status}","conclusion":{end},"app":{{"slug":"github-actions","databaseId":15368}},
            "workflowRun":{{"event":"{event}","workflow":{{"name":"CI","resourcePath":"/o/r/actions/workflows/lit.yml"}}}}}}}}"#
        )
    }
    /// The state and time lit reads for `names` on a head with these jobs and statuses.
    fn answer(names: &[&str], jobs: &[String], statuses: &str) -> Option<(String, String)> {
        let client = Client::unreachable();
        let checks = [Check::new(names)];
        let src = Sources {
            repository: "o/r",
            branch: "main",
            context: &checks[0].label,
            checks: &checks,
            early: false,
            unsettled: Default::default(),
            client: &client,
            seen: Default::default(),
        };
        let head = "a".repeat(40);
        let mut pr = json::parse(&format!(
            r#"{{"commits":{{"nodes":[{{"commit":{{"oid":"{head}","status":{{"contexts":[{statuses}]}},"statusCheckRollup":
            {{"contexts":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[{}]}}}}}}}}]}}}}"#,
            jobs.join(",")
        ))
        .unwrap();
        src.fold(&mut pr).unwrap();
        let row = src.trusted(&pr, &head)?;
        Some((
            string(row, "state").unwrap().to_owned(),
            string(row, "createdAt").unwrap_or("").to_owned(),
        ))
    }
    fn status(state: &str, who: &str) -> String {
        format!(
            r#"{{"context":"test","state":"{state}","createdAt":"2023-11-14T22:05:00Z","creator":{{"login":"{who}"}},
            "targetUrl":"https://github.com/o/r/actions/runs/9"}}"#
        )
    }
    #[test]
    fn an_actions_job_answers_like_a_commit_status() {
        let state = |jobs: &[String]| answer(&["job:test"], jobs, "").map(|a| a.0);
        let green = run("test", "COMPLETED", r#""SUCCESS""#, "10", "pull_request");
        assert_eq!(
            answer(&["job:test"], from_ref(&green), "").unwrap(),
            ("SUCCESS".into(), "2023-11-14T22:10:30Z".into())
        );
        assert_eq!(answer(&["job:other"], from_ref(&green), ""), None);
        // Another App's check of the same name, or a run of another repository, is no answer, and
        // neither is a run that the push of one of lit's own refs started.
        assert_eq!(state(&[green.replace("github-actions", "other-ci")]), None);
        assert_eq!(state(&[green.replace("com/o/r", "com/o/x")]), None);
        let pinned = green.replace(r#""app""#, r#""branch":{"name":"lit/ready/1"},"app""#);
        assert_eq!(state(&[pinned]), None);
        let ended = |name: &str, end: &str| {
            run(
                name,
                "COMPLETED",
                &format!("\"{end}\""),
                "10",
                "pull_request",
            )
        };
        for (end, expected) in [
            ("FAILURE", "FAILURE"),
            ("TIMED_OUT", "FAILURE"),
            ("CANCELLED", "CANCELLED"),
            ("SKIPPED", "SKIPPED"),
        ] {
            assert_eq!(state(&[ended("test", end)]).as_deref(), Some(expected));
        }
        // Skipped because a job it needs did not pass: that can be any job of the run.
        for (skipped, name, end, expected) in [
            ("test", "build", "FAILURE", "FAILURE"),
            ("test", "build", "CANCELLED", "CANCELLED"),
            ("test", "build", "SUCCESS", "SKIPPED"),
            ("test", "other / build", "FAILURE", "FAILURE"),
            ("a / test", "build", "FAILURE", "FAILURE"),
        ] {
            let jobs = [ended(skipped, "SKIPPED"), ended(name, end)];
            let said = answer(&[&format!("job:{skipped}")], &jobs, "");
            assert_eq!(said.unwrap().0, expected, "{skipped} after {name}");
        }
        // The newest run of a workflow and event counts; runs for different events must agree.
        for (status, expected) in [("QUEUED", "EXPECTED"), ("IN_PROGRESS", "PENDING")] {
            let open = run("test", status, "null", "11", "pull_request");
            assert_eq!(
                state(&[open, green.clone()]).as_deref(),
                Some(expected),
                "{status}"
            );
        }
        let again = run("test", "COMPLETED", r#""SUCCESS""#, "12", "pull_request");
        let red = run("test", "COMPLETED", r#""FAILURE""#, "10", "pull_request");
        assert_eq!(state(&[red, again.clone()]).as_deref(), Some("SUCCESS"));
        let push = run("test", "COMPLETED", r#""FAILURE""#, "09", "push");
        assert_eq!(state(&[push, again]).as_deref(), Some("FAILURE"));
    }
    #[test]
    fn several_checks_pass_together_or_not_at_all() {
        let green = run("test", "COMPLETED", r#""SUCCESS""#, "10", "pull_request");
        let lint = |status: &str, end: &str| run("lint", status, end, "20", "pull_request");
        let both = |jobs: &[String]| answer(&["job:test", "job:lint"], jobs, "");
        let ok = both(&[green.clone(), lint("COMPLETED", r#""SUCCESS""#)]).unwrap();
        assert_eq!(ok, ("SUCCESS".into(), "2023-11-14T22:20:30Z".into()));
        let state = |jobs: &[String]| both(jobs).map(|a| a.0);
        let ended = |end: &str| state(&[green.clone(), lint("COMPLETED", end)]);
        assert_eq!(ended(r#""FAILURE""#).as_deref(), Some("FAILURE"));
        assert_eq!(ended(r#""SKIPPED""#).as_deref(), Some("SKIPPED"));
        let running = state(&[green.clone(), lint("IN_PROGRESS", "null")]);
        assert_eq!(running.as_deref(), Some("PENDING"));
        // One that has not reported yet is not a pass, and a failure needs no one else's answer.
        assert_eq!(state(from_ref(&green)), None);
        let red = state(&[lint("COMPLETED", r#""FAILURE""#)]);
        assert_eq!(red.as_deref(), Some("FAILURE"));
        // A status and a job together, and nobody else's status under their label.
        let ours = status("SUCCESS", "github-actions");
        let mixed = |s: &str| answer(&["test", "job:test"], from_ref(&green), s).map(|a| a.0);
        assert_eq!(mixed(&ours).as_deref(), Some("SUCCESS"));
        assert_eq!(
            mixed(&ours.replace(r#""test""#, r#""test + job:test""#)),
            None
        );
    }
    #[test]
    fn a_plain_name_is_a_commit_status_and_nothing_else() {
        let job = run("test", "COMPLETED", r#""SUCCESS""#, "10", "pull_request");
        let red = run("test", "COMPLETED", r#""FAILURE""#, "10", "pull_request");
        let state = |jobs: &[String], s: &str| answer(&["test"], jobs, s).map(|a| a.0);
        // A job that shares the name says nothing before the status is posted, nor after it.
        assert_eq!(state(from_ref(&job), ""), None);
        let ours = status("SUCCESS", "github-actions");
        assert_eq!(state(&[red], &ours).as_deref(), Some("SUCCESS"));
        assert_eq!(state(&[job], &status("SUCCESS", "someone")), None);
    }
    #[test]
    fn everything_that_carries_a_required_name_must_pass() {
        let client = Client::unreachable();
        let src = Sources {
            repository: "o/r",
            branch: "main",
            context: "",
            checks: &[],
            early: false,
            unsettled: Default::default(),
            client: &client,
            seen: Default::default(),
        };
        let value = |s: &str| json::parse(s).unwrap();
        let state = |jobs: &[String], posted: &[String]| {
            let rows = |v: &[String]| v.iter().map(|s| value(s)).collect::<Vec<_>>();
            let reports = Reports {
                posted: rows(posted),
                runs: rows(jobs),
            };
            [Kind::Required(None), Kind::Required(Some(ACTIONS))].map(|kind| {
                src.answer(kind, "test", &reports)
                    .map(|r| string(&r, "state").unwrap().to_owned())
            })
        };
        let both = |state: &str| [Some(state.to_owned()), Some(state.to_owned())];
        let any = |state: &str| [Some(state.to_owned()), None];
        let job = |end: &str| run("test", "COMPLETED", end, "10", "pull_request");
        let theirs = job(r#""SUCCESS""#)
            .replace("github-actions", "other-ci")
            .replace("15368", "7");
        assert_eq!(state(&[], &[]), [None, None]);
        assert_eq!(state(from_ref(&theirs), &[]), any("SUCCESS"));
        assert_eq!(state(&[job(r#""SKIPPED""#)], &[]), both("SUCCESS"));
        assert_eq!(
            state(&[theirs], &[status("FAILURE", "someone")]),
            any("FAILURE")
        );
        let ours = [status("FAILURE", "github-actions")];
        assert_eq!(state(&[job(r#""SUCCESS""#)], &ours), both("FAILURE"));
    }
    /// A job, and what became of the run it is part of.
    pub(in crate::intake) fn part(name: &str, end: &str, at: &str, whole: &str) -> String {
        let quoted = |end: &str| match end {
            "QUEUED" | "IN_PROGRESS" => (end.to_owned(), "null".to_owned()),
            end => ("COMPLETED".to_owned(), format!("\"{end}\"")),
        };
        let (status, end) = quoted(end);
        let (all, over) = quoted(whole);
        run(name, &status, &end, at, "pull_request").replace(
            &format!(r#""checkSuite":{{"status":"{status}","conclusion":{end}"#),
            &format!(r#""checkSuite":{{"status":"{all}","conclusion":{over}"#),
        )
    }
    #[test]
    fn a_run_that_skipped_a_job_takes_back_nothing_an_earlier_one_said() {
        let state = |jobs: &[String]| answer(&["job:test"], jobs, "").map(|a| a.0);
        let test = |end: &str, at: &str| part("test", end, at, end);
        for (before, expected) in [
            ("SUCCESS", "SUCCESS"),
            ("FAILURE", "FAILURE"),
            ("IN_PROGRESS", "PENDING"),
            // It was cancelled, often by the run that then skipped the job: nobody tested anything.
            ("CANCELLED", "SKIPPED"),
            ("SKIPPED", "SKIPPED"),
        ] {
            let jobs = [test("SKIPPED", "12"), test(before, "11")];
            assert_eq!(state(&jobs).as_deref(), Some(expected), "{before}");
        }
        let three = [
            test("SKIPPED", "12"),
            test("CANCELLED", "11"),
            test("FAILURE", "10"),
        ];
        assert_eq!(state(&three).as_deref(), Some("FAILURE"));
        // Whoever really ran it last decides.
        let again = [test("SUCCESS", "12"), test("FAILURE", "11")];
        assert_eq!(state(&again).as_deref(), Some("SUCCESS"));
        assert_eq!(state(&three[1..]).as_deref(), Some("CANCELLED"));

        // The same job by job for a whole workflow: a label starts it again for one job alone.
        let whole = |jobs: &[String]| answer(&["workflow:CI"], jobs, "").map(|a| a.0);
        let labelled = |end: &str| {
            [
                part("size", end, "12", end),
                part("unit", "SKIPPED", "12", end),
            ]
        };
        let first = |size: &str, unit: &str, all: &str| {
            [part("size", size, "11", all), part("unit", unit, "11", all)]
        };
        let both = |a: &[String], b: &[String]| whole(&[a, b].concat());
        let now = labelled("SUCCESS");
        let old = first("SUCCESS", "FAILURE", "FAILURE");
        assert_eq!(both(&now, &old).as_deref(), Some("FAILURE"));
        let old = first("FAILURE", "SUCCESS", "FAILURE");
        assert_eq!(both(&now, &old).as_deref(), Some("SUCCESS"));
        let old = first("SUCCESS", "IN_PROGRESS", "IN_PROGRESS");
        assert_eq!(both(&now, &old).as_deref(), Some("PENDING"));
        let old = first("SUCCESS", "SUCCESS", "SUCCESS");
        assert_eq!(both(&now, &old).as_deref(), Some("SUCCESS"));
        assert_eq!(both(&labelled("FAILURE"), &old).as_deref(), Some("FAILURE"));
        // One that was allowed to fail did not, and before that run is over nobody knows.
        let old = first("SUCCESS", "FAILURE", "SUCCESS");
        assert_eq!(both(&now, &old).as_deref(), Some("SUCCESS"));
        let old = first("SUCCESS", "FAILURE", "IN_PROGRESS");
        assert_eq!(both(&now, &old).as_deref(), Some("PENDING"));
    }
    #[test]
    fn of_two_jobs_with_one_name_the_worse_one_counts() {
        let state = |ends: [&str; 2]| {
            let jobs = ends.map(|end| part("test", end, "10", "FAILURE"));
            answer(&["job:test"], &jobs, "").unwrap().0
        };
        assert_eq!(state(["SUCCESS", "FAILURE"]), "FAILURE");
        assert_eq!(state(["FAILURE", "SUCCESS"]), "FAILURE");
        assert_eq!(state(["SUCCESS", "IN_PROGRESS"]), "PENDING");
        // One stands in for the other where there is nothing to do.
        assert_eq!(state(["SUCCESS", "SKIPPED"]), "SUCCESS");
        assert_eq!(state(["SKIPPED", "SUCCESS"]), "SUCCESS");
    }
    #[test]
    fn a_job_that_no_run_really_ran_was_spared() {
        with_sources(|src| {
            let check = Check::new(&["workflow:CI"]);
            let names = |jobs: &[String]| {
                let reports = reports(jobs);
                let ran = src.ran(&check, &reports);
                let ran = ran.into_iter().map(|(_, name)| name).collect::<Vec<_>>();
                let spared = src.spared(&check, &reports);
                let spared: Vec<_> = spared.into_iter().map(|(_, name)| name).collect();
                format!("{} | {}", ran.join(" "), spared.join(" "))
            };
            let old = [
                part("unit", "SUCCESS", "10", "SUCCESS"),
                part("docs", "SKIPPED", "10", "SUCCESS"),
            ];
            assert_eq!(names(&old), "unit | docs");
            let labelled = [
                part("unit", "SKIPPED", "11", "SUCCESS"),
                part("docs", "SKIPPED", "11", "SUCCESS"),
                part("size", "SUCCESS", "11", "SUCCESS"),
            ];
            assert_eq!(names(&labelled), "size | docs unit");
            // An earlier run on the same head did run it.
            assert_eq!(
                names(&[old, labelled[..2].to_vec().try_into().unwrap()].concat()),
                "unit | docs"
            );
            // What another App reports is none of these.
            let theirs = part("lint", "SKIPPED", "10", "SUCCESS").replace("github-actions", "ci");
            assert_eq!(names(&[theirs]), " | ");
        });
    }
    #[test]
    fn a_job_that_the_newest_run_does_not_have_is_out_of_date() {
        with_sources(|src| {
            let check = Check::new(&["workflow:CI"]);
            let old = part("test (18)", "SUCCESS", "10", "SUCCESS");
            let gone = |newer: &[String]| {
                let all = reports(&[from_ref(&old), newer].concat());
                let ran = src.ran(&check, &all).into_iter().map(|(_, name)| name);
                (src.outdated("test (18)", &all), ran.collect::<Vec<_>>())
            };
            let new = |all: &str| part("test (20)", "SUCCESS", "12", all);
            assert_eq!(gone(&[]), (false, vec!["test (18)".into()]));
            assert_eq!(gone(&[new("SUCCESS")]), (true, vec!["test (20)".into()]));
            // It may still come, or that run knows it and had nothing for it to do.
            assert!(!gone(&[new("IN_PROGRESS")]).0);
            let skipped = part("test (18)", "SKIPPED", "12", "SUCCESS");
            assert!(!gone(&[new("SUCCESS"), skipped]).0);
            // One that did nothing at all says nothing, nor does one for another event.
            assert!(!gone(&[part("size", "SKIPPED", "12", "SUCCESS")]).0);
            assert!(!gone(&[new("SUCCESS").replace("pull_request", "push")]).0);
            assert!(!src.outdated("lint", &reports(&[old.clone(), new("SUCCESS")])));
        });
    }
    #[test]
    fn a_failure_in_any_run_on_a_commit_is_remembered() {
        with_sources(|src| {
            let check = Check::new(&["job:test"]);
            let fell = |jobs: &[String]| src.fell(&check, &reports(jobs));
            let test = |end: &str, at: &str| part("test", end, at, end);
            for end in ["FAILURE", "TIMED_OUT", "CANCELLED"] {
                assert!(fell(&[test("SUCCESS", "12"), test(end, "10")]), "{end}");
            }
            for end in ["SUCCESS", "SKIPPED", "IN_PROGRESS"] {
                assert!(!fell(&[test("SUCCESS", "12"), test(end, "10")]), "{end}");
            }
            // Its run excuses this one, and that one is not asked for.
            assert!(!fell(&[part("test", "FAILURE", "10", "SUCCESS")]));
            assert!(!fell(&[part("docs", "FAILURE", "10", "FAILURE")]));
        });
    }
    #[test]
    fn a_name_as_githubs_page_shows_it_is_put_right() {
        with_sources(|src| {
            let theirs = part("circle", "SUCCESS", "10", "SUCCESS").replace("github-actions", "ci");
            let jobs = reports(&[part("test", "SUCCESS", "10", "SUCCESS"), theirs]);
            let hint = |name: &str| src.hint(&Check::new(&[name]), &jobs);
            for shown in ["CI / test", "CI / test (pull_request)", "job:CI / test"] {
                let said = hint(shown);
                assert!(
                    said.ends_with("call it `job:test`, or `workflow:CI` for all of that workflow"),
                    "{shown}: {said}"
                );
            }
            assert!(hint("test").ends_with("call it `job:test`"));
            assert!(hint("job:circle").ends_with("call it `check:circle`"));
            assert_eq!(hint("job:test") + &hint("CI / lint"), "");
        });
    }
    #[test]
    fn a_question_that_takes_github_too_long_is_asked_in_parts() {
        let most = AtomicUsize::new(8);
        let all: Vec<u64> = (0..10).collect();
        let late = || Err(Error::Operation("GitHub 502: Bad Gateway".into()));
        let (mut asked, mut got) = (Vec::new(), Vec::new());
        let done = Sources::in_parts(&most, &all, |some, parts| {
            asked.push((some.len(), parts));
            if some.len() > 3 {
                return late();
            }
            got.extend_from_slice(some);
            Ok(())
        });
        assert!(done.is_ok());
        assert_eq!(got, all);
        let sizes: Vec<_> = asked.iter().map(|(n, _)| *n).collect();
        assert_eq!(sizes, [8, 4, 2, 2, 2, 2, 2]);
        assert!(asked.iter().all(|(_, parts)| *parts));
        // What cannot be asked in parts, or fails for another reason, is for the caller.
        let mut tries = 0;
        let mut once = |all: &[u64], why: &str| {
            let ended = Sources::in_parts(&most, all, |some, parts| {
                tries += 1;
                assert_eq!(parts, some.len() > 1);
                Err(Error::Operation(why.into()))
            });
            assert!(ended.is_err());
        };
        once(&all[..1], "GitHub 502: Bad Gateway");
        once(&all, "GitHub 403: Forbidden");
        assert_eq!((tries, most.load(Ordering::Relaxed)), (2, 2));
    }
    #[test]
    fn a_job_still_to_come_shows_in_its_run() {
        with_sources(|src| {
            let open = |jobs: &[String]| src.open(&reports(jobs));
            assert_eq!(open(&[]), None);
            let done = part("build", "SUCCESS", "10", "SUCCESS");
            assert_eq!(open(from_ref(&done)), None);
            let more = part("build", "SUCCESS", "10", "IN_PROGRESS");
            assert_eq!(open(&[done.clone(), more]).as_deref(), Some("CI"));
            let runs = part("deploy", "IN_PROGRESS", "11", "IN_PROGRESS");
            assert_eq!(open(&[done, runs.clone()]).as_deref(), Some("deploy"));
            // A check that another App never finishes holds up nothing but itself.
            assert_eq!(open(&[runs.replace("github-actions", "ci")]), None);
        });
    }
    pub(in crate::intake) fn reports(jobs: &[String]) -> Reports {
        Reports {
            posted: vec![],
            runs: jobs.iter().map(|s| json::parse(s).unwrap()).collect(),
        }
    }
    pub(in crate::intake) fn with_sources(mut see: impl FnMut(&Sources)) {
        let client = Client::unreachable();
        see(&Sources {
            repository: "o/r",
            branch: "main",
            context: "",
            checks: &[],
            early: false,
            unsettled: Default::default(),
            client: &client,
            seen: Default::default(),
        });
    }
    #[test]
    fn a_workflow_answers_with_its_newest_run_as_a_whole() {
        let state = |jobs: &[String]| answer(&["workflow:CI"], jobs, "").map(|a| a.0);
        let ended = |name: &str, end: &str, at: &str| {
            run(name, "COMPLETED", &format!("\"{end}\""), at, "pull_request")
        };
        assert_eq!(
            state(&[ended("unit", "SUCCESS", "10")]).as_deref(),
            Some("SUCCESS")
        );
        let old = ended("unit", "FAILURE", "10");
        assert_eq!(
            state(&[ended("unit", "SUCCESS", "12"), old.clone()]).as_deref(),
            Some("SUCCESS")
        );
        assert_eq!(state(from_ref(&old)).as_deref(), Some("FAILURE"));
        assert_eq!(
            state(&[old.replace(r#""name":"CI""#, r#""name":"Docs""#)]),
            None
        );
        // One job is done, the run is not.
        let open = run("unit", "QUEUED", "null", "12", "pull_request");
        assert_eq!(state(&[open]).as_deref(), Some("PENDING"));
    }
    fn pr(state: &str, merge: &str, review: &str, head: &str) -> Value {
        json::parse(&format!(
            r#"{{"state":"OPEN","isDraft":false,"baseRefName":"main","isCrossRepository":false,
            "headRepository":{{"nameWithOwner":"o/r"}},"headRefName":"topic","headRefOid":"{head}",
            "unresolvedReview":false,"isInMergeQueue":false,"autoMergeRequest":null,
            "reviewDecision":{review},"mergeStateStatus":"{merge}",
            "commits":{{"nodes":[{{"commit":{{"oid":"{}","status":{{"contexts":[{{"context":"trusted",
            "state":"{state}","createdAt":"2023-11-14T22:13:00Z","creator":{{"login":"github-actions"}},
            "targetUrl":"https://github.com/o/r/actions/runs/9"}}]}}}}}}]}}}}"#,
            "a".repeat(40)
        ))
        .unwrap()
    }
    /// A PR read earlier in the pass is reused until lit pushes, writes or waits; a fresh read
    /// never comes from it.
    #[test]
    fn pr_reads_are_reused_only_within_one_generation() {
        let client = Client::unreachable();
        let src = Sources {
            repository: "o/r",
            branch: "main",
            context: "trusted",
            checks: &[],
            early: false,
            unsettled: Default::default(),
            client: &client,
            seen: Default::default(),
        };
        let pr = object([("number", Value::Number("7".into()))]);
        let read: Pulled = [(7, (pr.clone(), Some("a".repeat(40))))]
            .into_iter()
            .collect();
        *src.seen.borrow_mut() = Some((super::super::coordinator::generation(), read.clone()));
        assert_eq!(src.pull_many(&[7]).unwrap(), read);
        assert!(src.pull_batch(7).is_err());
        // A PR not read yet, and a read that must be fresh, go to GitHub (unreachable here).
        assert!(src.pull_many(&[7, 8]).is_err());
        assert!(src.pull_fresh(&[7]).is_err());
        super::super::coordinator::PUSHES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(src.pull_many(&[7]).is_err());
    }
    /// Only an open PR with a passed check is read again while UNKNOWN, a bounded number of times.
    #[test]
    fn only_a_passed_unknown_source_is_read_again_and_only_so_often() {
        let client = Client::unreachable();
        let src = Sources {
            repository: "o/r",
            branch: "main",
            context: "trusted",
            checks: &[],
            early: false,
            unsettled: Default::default(),
            client: &client,
            seen: Default::default(),
        };
        let head = "a".repeat(40);
        let one = |state: &str, merge: &str| -> Pulled {
            [(7, (pr(state, merge, "null", &head), None))]
                .into_iter()
                .collect()
        };
        // Returns what is left and how often it was read again, `clean_at` being the read that
        // answers CLEAN.
        let settle = |sources: Pulled, clean_at: usize| {
            let mut reads = 0;
            let left = src
                .settle_with(sources, |numbers| {
                    assert_eq!(numbers, [7]);
                    reads += 1;
                    Ok(one(
                        "SUCCESS",
                        if reads == clean_at {
                            "CLEAN"
                        } else {
                            "UNKNOWN"
                        },
                    ))
                })
                .unwrap();
            let why = src.eligibility(&left[&7].0, &head).unwrap();
            (why, reads)
        };
        assert_eq!(settle(one("SUCCESS", "UNKNOWN"), 2), (None, 2));
        let held = "source review or branch requirements are incomplete (UNKNOWN)";
        assert_eq!(
            settle(one("SUCCESS", "UNKNOWN"), 0),
            (Some(held.into()), SETTLE_READS)
        );
        assert_eq!(settle(one("PENDING", "UNKNOWN"), 1), (Some(held.into()), 0));
        assert_eq!(settle(one("SUCCESS", "CLEAN"), 1), (None, 0));
    }
    /// Only a running required check, with nothing else wrong, counts as close to ready.
    #[test]
    fn only_a_running_required_check_is_close_to_ready() {
        let client = Client::new();
        let src = Sources {
            repository: "o/r",
            branch: "main",
            context: "trusted",
            checks: &[],
            early: false,
            unsettled: Default::default(),
            client: &client,
            seen: Default::default(),
        };
        let head = "a".repeat(40);
        let close_at = |pr: &Value, now: &str| {
            let reason = src.eligibility(pr, &head).unwrap().unwrap_or_default();
            src.awaiting_check(pr, &head, &reason, now).unwrap()
        };
        let soon = "2023-11-14T22:30:00Z";
        let close = |pr: &Value| close_at(pr, soon);
        assert!(close(&pr("PENDING", "BLOCKED", "null", &head)));
        assert!(close(&pr("EXPECTED", "UNSTABLE", "\"APPROVED\"", &head)));
        assert!(!close(&pr("FAILURE", "BLOCKED", "null", &head)));
        assert!(!close(&pr("ERROR", "BLOCKED", "null", &head)));
        assert!(!close(&pr("SUCCESS", "CLEAN", "null", &head)));
        // A PR that needs a rebase or has conflicts is not close, whatever its check says.
        assert!(!close(&pr("PENDING", "DIRTY", "null", &head)));
        assert!(!close(&pr("PENDING", "BEHIND", "null", &head)));
        // A pending status older than an hour is stuck, one from the future is not trusted.
        assert!(!close_at(
            &pr("PENDING", "BLOCKED", "null", &head),
            "2023-11-14T23:13:00Z"
        ));
        assert!(close_at(
            &pr("PENDING", "BLOCKED", "null", &head),
            "2023-11-14T23:12:59Z"
        ));
        assert!(!close_at(
            &pr("PENDING", "BLOCKED", "null", &head),
            "2023-11-14T22:12:59Z"
        ));
        assert!(!close(&pr(
            "PENDING",
            "BLOCKED",
            "\"CHANGES_REQUESTED\"",
            &head
        )));
        assert!(!close(&pr("PENDING", "BLOCKED", "null", &"b".repeat(40))));
    }
}
