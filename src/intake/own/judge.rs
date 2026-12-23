//! What the test of a batch has come to: which of its jobs ran and how they went, and whether those
//! are all that had to run. A run does not say what it left out, so lit reads the workflow files of
//! the batch for that.
use super::*;
use crate::workflow::{expression::Event, local, Workflow};
use guard::{ended, together, weight, Here, Job, Sources, OUTSIDE, POSTED};
use std::rc::Rc;

/// The workflows of one commit, by file name.
pub(in crate::intake) type Flows = BTreeMap<String, Workflow>;

/// A job of a test.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Done {
    /// The file of the workflow that has it, not of one that calls that, or `POSTED` or `OUTSIDE`.
    /// Empty where that does not show.
    pub file: String,
    /// What a pull request shows it as.
    pub name: String,
    /// It really ran, and nothing it said speaks against what it tested.
    pub ran: bool,
    /// It failed, and nobody said that it may.
    pub failed: bool,
    /// Seconds it took, and those until someone else had reported it; 0 while it is not over.
    pub took: u64,
}
impl Done {
    /// What lit remembers it by.
    pub fn key(&self) -> String {
        key(&self.file, &self.name)
    }
    /// Whether it is what someone asks for as `name`. `home`: the workflow that lit starts, which
    /// shows a job of one that it calls behind the name of the call.
    fn answers(&self, name: &str, home: Option<&str>) -> bool {
        let loose = self.file.is_empty() || Some(self.file.as_str()) == home;
        self.name == name || loose && self.name.ends_with(&format!(" / {name}"))
    }
}
pub(super) fn key(file: &str, name: &str) -> String {
    format!("{file}/{name}")
}
/// The name of the job that lit remembers as `key`.
pub(super) fn name_in(key: &str) -> &str {
    key.split_once('/').map_or(key, |(_, name)| name)
}
pub(super) type Jobs = Vec<Done>;

/// What has become of the test of a batch.
#[derive(Default)]
struct Outcome {
    /// As one commit status; None while there is nothing yet.
    row: Option<Value>,
    jobs: Jobs,
    /// Something passed: a job, or what another App or a person reports.
    any: bool,
    /// What is at work, as `Done::key` has it, and since when: its jobs, and what others do for it.
    work: Vec<(String, String)>,
    /// When its last job ended, if none is at work or waits.
    since: Option<String>,
    /// No job is at work, but one waits for a runner, for its turn or for someone's approval.
    queued: bool,
}
/// What somebody else has to report about a pull request.
#[derive(Default)]
pub(super) struct Elsewhere {
    /// When the first job there began, and when the last one of the repository's own was over.
    pub first: String,
    pub over: String,
    /// What is still missing.
    pub owed: Vec<String>,
    /// What is there, and how many seconds after `first` it was.
    pub took: Times,
}
/// What the test of a flight has come to.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Verdict {
    /// Nothing has started yet.
    Unseen,
    Running,
    Green,
    Red,
    /// It is over without an answer.
    Void(String),
    /// It passed without this job, which had to be part of it; empty if none ran at all.
    Short(String),
}
pub(super) struct Seen {
    pub verdict: Verdict,
    /// The deciding check: its name, page and time.
    pub row: Value,
    pub jobs: Jobs,
    /// The jobs that do, each with its seconds so far, of which no pull request shows how long they
    /// take.
    pub slow: Vec<(String, u64)>,
    /// It goes on for far longer than usual, or one of its jobs was cut off when it nearly did.
    pub spent: bool,
    /// None of them runs, but one waits for a runner, for its turn or for someone's approval.
    pub queued: bool,
    /// The page of the run that decides, or that what is missing can still come from.
    pub page: String,
    /// It has no job yet, and is not waiting for its turn.
    pub jobless: bool,
    /// All that runs for it is over, and somebody else has yet to report this.
    pub awaits: Option<String>,
}

impl Seen {
    /// Those of its jobs that are what `is` says.
    pub fn names(&self, is: impl Fn(&Done) -> bool) -> Names {
        let jobs = self.jobs.iter().filter(|d| is(d));
        jobs.map(Done::key).collect()
    }
}

/// Whether a run is as good as if its job `name` had passed where that fails, or None where that is
/// open.
fn may_fail(flows: &Flows, file: &str, name: &str, event: Event) -> Option<bool> {
    let jobs = flows.get(file).map_or(vec![], |w| w.named(name, event));
    match jobs.first() {
        Some(job) if jobs.iter().all(|j| j.may_fail == job.may_fail) => job.may_fail,
        Some(_) => None,
        None => Some(false),
    }
}
/// The workflow that a job of `workflow` is from, as `Workflow::place` finds it, and the name it has
/// there.
fn place<'n>(flows: &'n Flows, workflow: &str, name: &'n str) -> (&'n str, &'n str) {
    let place = flows.get(workflow).map(|w| w.place(name));
    let (file, name) = place.unwrap_or((None, name));
    (file.unwrap_or(""), name)
}
/// Which of `jobs` can be what a pull request's own run of the workflow `file` calls `name`. The
/// workflow that lit starts on a batch (`home`) can have the tests itself, or call some that are not
/// in the repository: where it has nothing of that file, the name has to do. That can fit several.
fn known_as<'a>(jobs: &'a [Done], file: &str, name: &str, home: Option<&str>) -> Vec<&'a Done> {
    let a_job = file != POSTED && file != OUTSIDE;
    let loose = home.is_some() && a_job && !jobs.iter().any(|d| d.file == file);
    let near = |d: &&Done| match loose {
        true => d.file.is_empty() || Some(d.file.as_str()) == home,
        false => d.file == file,
    };
    let (itself, others): (Vec<_>, Vec<_>) =
        { jobs.iter().filter(near) }.partition(|d| d.name == name);
    if !loose || !itself.is_empty() {
        return itself;
    }
    let end = format!(" / {name}");
    { others.into_iter() }
        .filter(|d| d.name.ends_with(&end))
        .collect()
}
/// Whether one of the checks `missing` on a pull request can still come from the run of `job`. A job
/// shows up once those it waits for are done, and a workflow at once or not at all. Any job can post a
/// status, and another App often reports what it makes of a run once that is over. `flows`: the
/// workflows there.
pub(super) fn can_come(
    missing: &[&(Kind, String)],
    job: &Job,
    flows: &Flows,
    branch: &str,
) -> bool {
    missing.iter().any(|(kind, name)| match kind {
        Kind::Workflow => false,
        Kind::Status => true,
        kind if kind.foreign() => true,
        _ => flows.get(job.file()).is_none_or(|flow| {
            let jobs = flow.named(name, Event::Pull(branch));
            jobs.iter().any(|job| job.runs != Some(false))
        }),
    })
}
fn failed(job: &Job) -> bool {
    job.end().is_some_and(|end| ended(end) == "FAILURE")
}
fn fine(job: &Job) -> bool {
    matches!(job.end(), Some("SUCCESS" | "SKIPPED" | "NEUTRAL"))
}
fn state(row: &Value) -> &str {
    string(row, "state").unwrap_or("")
}

impl Sources<'_> {
    /// Seconds that each job took which ran on one of these commits, as `Done::key` has it: the longest
    /// time of each, or whichever of two `pick` takes. What someone else reports counts from when the
    /// first job there began.
    pub(super) fn times<'r>(
        &self,
        all: impl Iterator<Item = &'r Reports>,
        pick: fn(u64, u64) -> u64,
    ) -> Times {
        let mut times = Times::new();
        let mut note = |key: String, took: u64| {
            let known = times.entry(key).or_insert(took);
            *known = pick(took, *known);
        };
        for reports in all {
            let jobs = self.jobs_of(&reports.runs);
            let first = jobs.iter().map(|j| j.began()).filter(|at| !at.is_empty());
            let first = first.min().unwrap_or("");
            let after = |at: &str| super::seconds(first, at).unwrap_or(0).max(0) as u64;
            for job in jobs.iter().filter(|j| j.ran()) {
                let took = if job.run > 0 {
                    job.took()
                } else {
                    after(job.over())
                };
                note(key(job.file(), job.name), took);
            }
            let posted = { reports.posted.iter() }.filter(|s| !first.is_empty() && passed(s));
            for status in posted {
                let at = string(status, "createdAt").unwrap_or("");
                note(
                    key(POSTED, string(status, "context").unwrap_or("")),
                    after(at),
                );
            }
        }
        times
    }
    /// What is at work on a commit for `check`, as `Done::key` has it, and since when: what that asks
    /// for, and what has to be over before some of it shows. `flows`: the workflows there.
    pub(super) fn at_work(
        &self,
        check: &Check,
        reports: &Reports,
        flows: &Flows,
    ) -> Vec<(String, String)> {
        let jobs = self.jobs_of(&reports.runs);
        let missing = self.missing(check, reports);
        let comes = |j: &Job| j.run > 0 && can_come(&missing, j, flows, self.branch);
        let its = jobs
            .iter()
            .filter(|j| j.works() && (self.asks(check, j) || comes(j)));
        its.map(|j| (key(j.file(), j.name), j.began().to_owned()))
            .collect()
    }
    /// The names of `check` that somebody else can report, and has neither passed nor failed.
    fn owed<'c>(&self, check: &'c Check, reports: &Reports) -> Vec<&'c String> {
        let open = |row: Value| matches!(state(&row), "PENDING" | "EXPECTED");
        let names = { check.names.iter() }.filter(|(kind, _)| kind.foreign());
        names
            .filter(|(kind, name)| self.answer(*kind, name, reports).is_none_or(open))
            .map(|(_, name)| name)
            .collect()
    }
    /// Whether one of the repository's own jobs, those of `jobs` or one that its workflows have for a pull
    /// request, reports `name`.
    fn at_home(&self, name: &str, jobs: &[Job], flows: &Flows) -> bool {
        let end = format!(" / {name}");
        let same = |j: &Job| j.run > 0 && (j.name == name || j.name.ends_with(&end));
        let there = |w: &Workflow| !w.named(name, Event::Pull(self.branch)).is_empty();
        jobs.iter().any(same) || flows.values().any(there)
    }
    /// What somebody else has to report of `check` for a pull request.
    pub(super) fn elsewhere(&self, check: &Check, reports: &Reports, flows: &Flows) -> Elsewhere {
        let jobs = self.jobs_of(&reports.runs);
        let began = { jobs.iter().map(Job::began) }.filter(|at| !at.is_empty());
        let first = began.min().unwrap_or("");
        let over = { jobs.iter() }.filter(|j| j.run > 0).map(|j| j.over());
        let mut theirs = Elsewhere {
            first: first.to_owned(),
            over: over.max().unwrap_or(first).to_owned(),
            ..Elsewhere::default()
        };
        let names = { check.names.iter() }.filter(|(kind, _)| kind.foreign());
        for (kind, name) in names.filter(|(_, name)| !self.at_home(name, &jobs, flows)) {
            match self.answer(*kind, name, reports) {
                Some(row) if passed(&row) => {
                    let at = string(&row, "createdAt").unwrap_or("");
                    if let Ok(took) = super::seconds(first, at) {
                        theirs.took.insert(name.clone(), took.max(0) as u64);
                    }
                }
                Some(row) if !matches!(state(&row), "PENDING" | "EXPECTED") => {}
                _ => theirs.owed.push(name.clone()),
            }
        }
        theirs
    }
    /// The workflows of which a pull request waits for a run to end.
    pub(super) fn awaited<'r>(
        &self,
        check: &Check,
        reports: &'r Reports,
        flows: &Flows,
    ) -> BTreeSet<&'r str> {
        let missing = self.missing(check, reports);
        let mut jobs = self.jobs_of(&reports.runs);
        jobs.retain(|j| j.run > 0 && string(j.suite, "status") != Some("COMPLETED"));
        jobs.retain(|j| self.asks(check, j) || can_come(&missing, j, flows, self.branch));
        jobs.into_iter().map(|j| j.workflow).collect()
    }
    /// What has become of the run of `workflow` that lit started on a batch. Each of its jobs counts,
    /// apart from the one lit itself runs in (`here`), which passes or fails for reasons of its own,
    /// and those that are `about` a pull request itself. So does whatever else reports something that
    /// `lands` asks for.
    fn dispatched(
        &self,
        workflow: &str,
        here: &Here,
        lands: &Check,
        reports: &Reports,
        flows: &Flows,
        about: impl Fn(&str, &str) -> bool,
    ) -> Outcome {
        let file = format!("/actions/workflows/{workflow}");
        let mut all = self.jobs_of(&reports.runs);
        all.retain(|j| j.event == "workflow_dispatch" && j.path.ends_with(&file));
        let newest = all.iter().map(|j| j.run).max().unwrap_or(0);
        if newest == 0 {
            return Outcome::default();
        }
        all.retain(|j| j.run == newest);
        // GitHub takes no failure under a name that a branch asks for, whatever the run makes of it.
        let asked = |name: &str| lands.job(place(flows, workflow, name).1);
        let may = |name: &str| {
            let (file, own) = place(flows, workflow, name);
            match asked(name) {
                true => Some(false),
                false => may_fail(flows, file, own, Event::Batch),
            }
        };
        let aside = |name: &str| {
            let (file, name) = place(flows, workflow, name);
            about(file, name)
        };
        let (own, rest): (Vec<&Job>, Vec<&Job>) = all.iter().partition(|j| {
            !here.job.is_empty() && (j.workflow, j.name) == (&here.workflow, &here.job)
        });
        let (others, jobs): (Vec<&Job>, Vec<_>) = rest.into_iter().partition(|j| aside(j.name));
        let suite = all[0].suite;
        let done = string(suite, "status") == Some("COMPLETED");
        // The run is not over while lit's own job waits or runs in it. That job needs the others, so
        // it only shows once they are.
        let over = done || (!own.is_empty() && jobs.iter().all(|j| j.end().is_some()));
        // What Actions makes of all of it, and before that of the jobs that lit's own needs. Neither
        // says anything where one that does not count went wrong.
        let clean = others.iter().all(|j| fine(j));
        let inside = here.run == Some(newest);
        let whole = string(suite, "conclusion");
        let whole = whole.filter(|_| done && clean && own.iter().all(|j| fine(j)));
        let told = here.result().filter(|_| inside && over && clean);
        // Of two jobs with one name GitHub can show only the later one.
        let mut hidden = here.failed.iter().filter(|_| inside);
        let hidden = hidden.find(|name| !aside(name) && may(name) == Some(false));
        let red = { jobs.iter() }.filter(|j| failed(j) && may(j.name) == Some(false));
        let red = red.map(|j| j.name).chain(hidden.map(String::as_str));
        let red = red.min_by_key(|name| !asked(name));
        // One that may fail or not.
        let open = jobs.iter().find(|j| failed(j) && may(j.name).is_none());
        let cut = jobs.iter().find(|j| !fine(j) && !failed(j));
        let bad = open.or(cut);
        let name = bad.map_or("", |j| j.name);
        let (said, name) = match (whole, red, told) {
            (_, Some(red), _) if asked(red) => ("FAILURE", red),
            (Some("SUCCESS" | "SKIPPED" | "NEUTRAL"), ..) => ("SUCCESS", ""),
            (_, Some(red), _) => ("FAILURE", red),
            (Some(end), ..) => (ended(end), name),
            _ if !over => ("PENDING", ""),
            (.., Some(end)) if end != "SUCCESS" => (end, name),
            (.., None) if open.is_some() && done => ("FAILURE", name),
            // Its run will say what it makes of that.
            (.., None) if open.is_some() => ("PENDING", ""),
            _ => match cut {
                Some(job) => (ended(job.end().unwrap_or("STALE")), job.name),
                None => ("SUCCESS", ""),
            },
        };
        let at = jobs.iter().filter_map(|j| string(j.row, "completedAt"));
        let mut row = object([
            ("state", said.into()),
            ("createdAt", at.max().unwrap_or("").into()),
            ("targetUrl", all[0].link.into()),
            ("context", name.into()),
        ]);
        // One that was allowed to fail did its work.
        let good = said == "SUCCESS";
        let ran = |j: &Job| j.end() == Some("SUCCESS") || (failed(j) && good);
        let guilty = |j: &Job| failed(j) && !good && may(j.name) != Some(true);
        let found = jobs.iter().map(|j| (j.name, ran(j), guilty(j), j.took()));
        let found = found.chain(hidden.map(|name| (name.as_str(), false, true, 0)));
        let found = found.map(|(name, ran, failed, took)| {
            let (file, name) = place(flows, workflow, name);
            let (file, name) = (file.to_owned(), name.to_owned());
            Done {
                file,
                name,
                ran,
                failed,
                took,
            }
        });
        let found: Jobs = found.collect();
        let mut work = self.at_work(lands, reports, flows);
        work.retain(|(it, _)| it.starts_with(&key(OUTSIDE, "")));
        work.extend(jobs.iter().filter(|j| j.works()).map(|j| {
            let (file, name) = place(flows, workflow, j.name);
            (key(file, name), j.began().to_owned())
        }));
        if let Some(theirs) = self.besides(workflow, lands, reports) {
            match weight(state(&theirs)) {
                3 => row = theirs,
                2 if said == "SUCCESS" => row = theirs,
                _ => {}
            }
        }
        self.outcome(Some(row), &jobs, work, found, reports)
    }
    /// The jobs in the runs on a commit that `check` does not ask for, and that one has to wait for
    /// which it asks for by its name: such a job often only says how those went.
    fn ahead<'j, 'v>(&self, check: &Check, jobs: &'j [Job<'v>], flows: &Flows) -> Vec<&'j Job<'v>> {
        let event = Event::Pull(self.branch);
        let mut found = Vec::new();
        let asked = |j: &&Job| j.run > 0 && self.asks(check, j);
        for job in jobs.iter().filter(asked) {
            let rest = |j: &&Job| j.run == job.run && !self.asks(check, j);
            let mut rest = jobs.iter().filter(rest).peekable();
            let flow = flows.get(job.file()).filter(|_| rest.peek().is_some());
            let Some(flow) = flow else {
                continue;
            };
            let its = flow.named(job.name, event).into_iter();
            let ids: Vec<_> = its.flat_map(|job| flow.ahead(&job.id)).collect();
            if !ids.is_empty() {
                found.extend(rest.filter(|j| flow.is_among(&ids, j.name, event)));
            }
        }
        found
    }
    /// What really ran on a pull request's commit for `check`, as `ran` has it, and before that.
    pub(super) fn all_ran(&self, check: &Check, reports: &Reports, flows: &Flows) -> guard::Ran {
        let all = self.jobs_of(&reports.runs);
        let ahead = self.ahead(check, &all, flows).into_iter();
        let ahead = ahead.filter(|j| j.ran() && !Self::replaced(j, &all));
        let ahead = ahead.map(|j| (j.file().to_owned(), j.name.to_owned()));
        let mut found = self.ran(check, reports);
        found.extend(ahead);
        found
    }
    /// What anybody but a run of `workflow` says about a batch under the names that `check` asks for.
    fn besides(&self, workflow: &str, check: &Check, reports: &Reports) -> Option<Value> {
        let mut rest = Reports {
            posted: reports.posted.clone(),
            runs: reports.runs.clone(),
        };
        self.leave_out(&mut rest, Some(workflow), "");
        let says = check.names.iter().filter_map(|(kind, name)| {
            let row = self.answer(*kind, name, &rest)?;
            with(&row, "context", name.as_str().into()).ok()
        });
        together(says.collect())
    }
    /// The same for a batch that is a pull request, on which every workflow runs by itself. A skipped
    /// job passes here as it does on any other.
    fn tested(&self, check: &Check, reports: &Reports, flows: &Flows) -> Outcome {
        let mut jobs = self.jobs_of(&reports.runs);
        jobs.retain(|j| j.run > 0);
        let jobs: Vec<_> = jobs.iter().collect();
        let said = self.says(check, reports);
        let row = match said.as_ref().is_some_and(passed) {
            true => self.unfinished(check, reports, flows).or(said),
            false => self.failing(check, &jobs, flows).or(said),
        };
        let found = jobs.iter().map(|j| Done {
            file: j.file().to_owned(),
            name: j.name.to_owned(),
            ran: j.ran() || (failed(j) && self.may(flows, j) == Some(true)),
            failed: failed(j) && !j.ran() && self.may(flows, j) != Some(true),
            took: j.took(),
        });
        let work = self.at_work(check, reports, flows);
        self.outcome(row, &jobs, work, found.collect(), reports)
    }
    fn may(&self, flows: &Flows, job: &Job) -> Option<bool> {
        may_fail(flows, job.file(), job.name, Event::Pull(self.branch))
    }
    /// A job that failed in a run which is not over, and decides about `check` all the same, as a
    /// commit status.
    fn failing(&self, check: &Check, jobs: &[&Job], flows: &Flows) -> Option<Value> {
        let same = |a: &Job, b: &Job| (a.path, a.event) == (b.path, b.event);
        let newest = |j: &Job| {
            jobs.iter()
                .all(|other| !same(other, j) || other.run <= j.run)
        };
        let asked = |j: &Job| {
            let mut names = check.names.iter();
            names.any(|(kind, name)| match kind {
                Kind::Workflow => self.counts(j, *kind, name),
                // GitHub skips what needs it.
                _ => jobs.iter().any(|other| {
                    let skipped = other.end() == Some("SKIPPED");
                    other.run == j.run && skipped && self.counts(other, *kind, name)
                }),
            })
        };
        let red = jobs.iter().filter(|j| failed(j) && newest(j) && asked(j));
        let job = { red }.find(|j| self.may(flows, j) == Some(false))?;
        with(&job.says("FAILURE", job.over()), "context", job.name.into()).ok()
    }
    /// A run that is not over, and can still have a job that `check` asks for by its name, as a
    /// commit status. `flows`: the workflows of that commit.
    fn unfinished(&self, check: &Check, reports: &Reports, flows: &Flows) -> Option<Value> {
        let jobs = self.jobs_of(&reports.runs);
        let event = Event::Pull(self.branch);
        let more = |job: &&Job| {
            let Some(flow) = flows.get(job.file()) else {
                return false; // GitHub's own, or another App's
            };
            // A job that waits for others only shows once those are done.
            let run = jobs.iter().filter(|j| j.run == job.run);
            let shown = run.filter_map(|j| match flow.named(j.name, event).as_slice() {
                [one] => Some(one.id.clone()),
                _ => None,
            });
            let shown: BTreeSet<_> = shown.collect();
            let names = check.names.iter().filter(|(kind, _)| kind.of_a_job());
            { names }.any(|(_, name)| {
                let there = flow.named(name, event).into_iter();
                { there }.any(|j| j.runs != Some(false) && !shown.contains(&j.id))
            })
        };
        let goes = |j: &&Job| j.run > 0 && string(j.suite, "status") != Some("COMPLETED");
        let job = jobs.iter().filter(goes).find(more)?;
        Some(job.says("PENDING", job.began()))
    }
    fn outcome(
        &self,
        row: Option<Value>,
        jobs: &[&Job],
        work: Vec<(String, String)>,
        mut found: Jobs,
        reports: &Reports,
    ) -> Outcome {
        for posted in &reports.posted {
            let name = string(posted, "context").unwrap_or("");
            if self.ours(posted, name) {
                found.push(Done {
                    file: POSTED.to_owned(),
                    name: name.to_owned(),
                    ran: state(posted) == "SUCCESS",
                    failed: weight(state(posted)) == 3,
                    took: 0,
                });
            }
        }
        let checks = self.jobs_of(&reports.runs);
        let theirs = checks.iter().filter(|j| j.run == 0);
        found.extend(theirs.map(|j| Done {
            file: OUTSIDE.to_owned(),
            name: j.name.to_owned(),
            ran: j.ran(),
            failed: failed(j),
            took: j.took(),
        }));
        // Several can have one name.
        found.sort_by_cached_key(Done::key);
        found.dedup_by(|next, first| {
            let same = (&next.file, &next.name) == (&first.file, &first.name);
            if same {
                first.ran |= next.ran;
                first.failed |= next.failed;
                first.took = first.took.max(next.took);
            }
            same
        });
        let busy = jobs.iter().any(|j| j.works());
        let waits = |j: &&Job| j.end().is_none() && !j.works();
        let queued = !busy && jobs.iter().any(waits);
        let last = jobs.iter().filter(|j| j.end().is_some()).map(|j| j.over());
        Outcome {
            row,
            any: found.iter().any(|d| d.ran)
                || reports.posted.iter().any(|s| state(s) == "SUCCESS"),
            jobs: found,
            work,
            // Between two jobs none is open.
            since: (!busy && !queued).then(|| last.max().unwrap_or("").to_owned()),
            queued,
        }
    }
    /// `reports` without the checks that are `about` a pull request itself. A run that had one is
    /// what the rest of it is.
    fn without(
        &self,
        reports: &Reports,
        flows: &Flows,
        about: impl Fn(&str, &str) -> bool,
    ) -> Reports {
        let jobs = self.jobs_of(&reports.runs);
        let (dropped, rest): (Vec<_>, Vec<_>) = jobs.iter().partition(|j| about(j.file(), j.name));
        let end = |run: u64| {
            let rest = rest.iter().filter(|j| j.run == run && !fine(j));
            let bad = rest.filter(|j| !failed(j) || self.may(flows, j) != Some(true));
            let ends = bad.filter_map(|j| j.end()).map(ended);
            ends.max_by_key(|end| weight(end)).unwrap_or("SUCCESS")
        };
        let runs = reports.runs.iter().filter_map(|row| {
            let job = self.jobs_of(std::slice::from_ref(row));
            let job = job.first();
            let file = job.map_or("", |j| j.file());
            if about(file, string(row, "name").unwrap_or("")) {
                return None;
            }
            let run = job.map_or(0, |j| j.run);
            let suite = row.get("checkSuite")?;
            let bad = string(suite, "status") == Some("COMPLETED")
                && string(suite, "conclusion") != Some("SUCCESS");
            if run == 0 || !bad || !dropped.iter().any(|j| j.run == run) {
                return Some(row.clone());
            }
            let suite = with(suite, "conclusion", end(run).into()).ok()?;
            with(row, "checkSuite", suite).ok()
        });
        let posted = reports.posted.iter();
        let posted = posted.filter(|s| !about("", string(s, "context").unwrap_or("")));
        Reports {
            runs: runs.collect(),
            posted: posted.cloned().collect(),
        }
    }
}

impl Own {
    /// What starts the test of a batch.
    pub(super) fn event<'a>(&self, branch: &'a str) -> Event<'a> {
        match self.dispatch {
            Some(_) => Event::Batch,
            None => Event::Pull(branch),
        }
    }
}

#[allow(clippy::too_many_arguments)]
impl Intake<'_> {
    /// The workflows of `commit`, each with those that it calls.
    pub(super) fn flows(&self, commit: &str) -> Result<Rc<Flows>> {
        let Some(folder) = self.id_of(commit, WORKFLOWS) else {
            return Ok(Rc::default());
        };
        if let Some(known) = self.flows.borrow().get(&folder) {
            return Ok(known.clone());
        }
        let listed = self.repo.text(&["ls-tree", "-z", &folder], None)?;
        let (mut names, mut ids) = (Vec::new(), Vec::new());
        for row in listed.split('\0').filter(|row| !row.is_empty()) {
            let (about, name) = row.split_once('\t').ok_or("Invalid Git tree")?;
            let mut about = about.split(' ').skip(1);
            let yaml = name.ends_with(".yml") || name.ends_with(".yaml");
            if let (Some("blob"), Some(id), true) = (about.next(), about.next(), yaml) {
                names.push(name.to_owned());
                ids.push(id.to_owned());
            }
        }
        let texts = crate::merge_tree::objects(&self.repo, &ids, "blob")?;
        let read = names.into_iter().zip(texts).map(|(name, text)| {
            let text = String::from_utf8_lossy(&text).into_owned();
            let flow = Workflow::read(&name, text);
            (name, flow)
        });
        let read: Flows = read.collect();
        let at = |path: &str| {
            let file = local(path)?.strip_prefix(WORKFLOWS)?;
            read.get(file.strip_prefix('/')?).cloned()
        };
        let mut flows = read.clone();
        flows.values_mut().for_each(|w| w.follow(&at, &[]));
        let flows = Rc::new(flows);
        self.flows.borrow_mut().insert(folder, flows.clone());
        Ok(flows)
    }
    /// What the test of `flight` has come to.
    pub(super) fn look(
        &self,
        own: &Own,
        rules: &Rules,
        train: &Train,
        flight: &Flight,
        reports: &Reports,
        sources: &SourceMap,
        times: &Times,
        now: &str,
    ) -> Result<Seen> {
        let flows = self.flows(&flight.tip)?;
        let about = |file: &str, name: &str| rules.aside(own, file, name);
        let (lands, rest) = (&rules.lands, self.src.without(reports, &flows, about));
        let mut test = match &own.dispatch {
            Some(workflow) => self
                .src
                .dispatched(workflow, &self.here, lands, reports, &flows, about),
            None => self.src.tested(lands, &rest, &flows),
        };
        let row = test.row.take().unwrap_or(Value::Null);
        // Whoever else reports something can do that long after the last job, and at once.
        for d in &mut test.jobs {
            let end = match d.file.as_str() {
                POSTED => { reports.posted.iter() }
                    .find(|s| string(s, "context") == Some(&d.name))
                    .and_then(|s| string(s, "createdAt")),
                OUTSIDE => { self.src.jobs_of(&reports.runs).iter() }
                    .find(|j| j.run == 0 && j.name == d.name && j.end().is_some())
                    .and_then(|j| string(j.row, "completedAt")),
                _ => continue,
            };
            let took = end.and_then(|end| seconds(&flight.asked, end).ok());
            d.took = took.unwrap_or(0).max(0) as u64;
        }
        let ours = |name: &str| {
            let end = format!(" / {name}");
            let same = |d: &Done| d.name == name || d.name.ends_with(&end);
            let mut its = { test.jobs.iter() }.filter(|d| d.file != OUTSIDE && d.file != POSTED);
            let there = |flow: &Workflow| !flow.named(name, own.event(self.src.branch)).is_empty();
            its.any(same) || flows.values().any(there)
        };
        let mut owed = self.src.owed(lands, &rest);
        owed.retain(|name| !ours(name));
        // Time counts from when a job began: a wait for a runner says nothing about the test.
        let ago = |at: &str| since(if at.is_empty() { &flight.asked } else { at }, now);
        let still = test.since.as_deref().map(ago);
        let of_others = |name: &str| [OUTSIDE, POSTED].map(|file| key(file, name));
        let allowed = |it: &String| train.allows(it, times);
        let mut slow: Vec<_> = { test.work.iter() }
            .map(|(it, at)| (it.clone(), ago(at)))
            .filter(|(it, seconds)| *seconds >= allowed(it))
            .collect();
        // Where nothing is at work someone else has yet to report, or GitHub has lost the rest.
        let wait = owed.iter().map(|name| {
            let known = |it: &String| train.jobs.contains_key(it) || times.contains_key(it);
            let names = of_others(name).into_iter().filter(known);
            names
                .map(|it| allowed(&it))
                .max()
                .unwrap_or(PATIENCE as i64)
        });
        let wait = wait.max().unwrap_or(3600);
        let rests = test.work.is_empty() && still.is_some_and(|s| s >= wait);
        let late = rests || !slow.is_empty();
        // One that never reported on a batch does not wait for something in this one.
        let mute = owed.iter().copied().find(|name| {
            let mut names = of_others(name).into_iter();
            !names.any(|it| train.jobs.contains_key(&it))
        });
        let its_own = |it: &str| !it.starts_with(&key(OUTSIDE, ""));
        let mute = mute.filter(|_| !slow.iter().any(|(it, _)| its_own(it)));
        let shown = !rest.runs.is_empty() || !rest.posted.is_empty();
        let endless = || match mute {
            Some(name) => Verdict::Short(name.clone()),
            None => Verdict::Void("still running after far longer than usual".into()),
        };
        let mut awaits = None;
        let verdict = match string(&row, "state") {
            None if own.dispatch.is_some() || !shown => Verdict::Unseen,
            None => {
                let missing = self.src.missing(lands, &rest);
                let foreign = missing
                    .iter()
                    .any(|(kind, name)| kind.foreign() && !ours(name));
                let silent = still.is_some_and(|s| s >= SILENT) && !foreign;
                match missing.first() {
                    // All that ran for the batch is over, and this is not among it.
                    Some((_, name)) if self.src.open(&rest).is_none() && (silent || late) => {
                        Verdict::Short(name.clone())
                    }
                    _ if late => endless(),
                    _ => Verdict::Running,
                }
            }
            Some("FAILURE" | "ERROR") => Verdict::Red,
            Some("PENDING" | "EXPECTED") if late => endless(),
            Some("PENDING" | "EXPECTED") => Verdict::Running,
            Some(_) if passed(&row) => {
                let (group, jobs) = (&flight.group, &test.jobs);
                let lacks = self
                    .untold(own, rules, train, &test, &flows)
                    .or_else(|| self.lacking(own, rules, group, sources, jobs, &flight.tip));
                // Whoever reports these can take a while to do it.
                let heard = |name: &String| {
                    let kind = Kind::Required(None);
                    let ran = |d: &Done| {
                        d.ran && (d.name == *name || d.name.ends_with(&format!(" / {name}")))
                    };
                    self.src.answer(kind, name, reports).is_some() || jobs.iter().any(ran)
                };
                let other = rules.others.iter().find(|name| !heard(name));
                let at = string(&row, "createdAt").unwrap_or("");
                match (lacks, other) {
                    (Some(job), _) => Verdict::Short(job),
                    (None, None) => Verdict::Green,
                    (None, Some(name)) if ago(at) >= SILENT => Verdict::Short(name.clone()),
                    (None, Some(name)) => {
                        awaits = Some(name.clone());
                        Verdict::Running
                    }
                }
            }
            Some(state) => Verdict::Void(state.to_ascii_lowercase().replace('_', " ")),
        };
        let all = self.src.jobs_of(&reports.runs);
        let page = string(&row, "targetUrl").or_else(|| {
            let missing = self.src.missing(lands, &rest);
            let goes = |j: &&Job| j.run > 0 && string(j.suite, "status") != Some("COMPLETED");
            let mut open = all.iter().filter(goes);
            open.find(|j| can_come(&missing, j, &flows, self.src.branch))
                .map(|j| j.link)
        });
        let page = page.unwrap_or("").to_owned();
        let theirs = || {
            let over = still.is_some() && test.work.is_empty() && self.src.open(&rest).is_none();
            let missing = self.src.missing(lands, &rest);
            let only = missing.iter().all(|(_, name)| owed.contains(&name));
            let running = own.dispatch.is_none() && verdict == Verdict::Running;
            { owed.first() }.filter(|_| running && over && only)
        };
        let awaits = awaits.or_else(|| theirs().map(|name| (*name).clone()));
        let mut its = { all.iter() }
            .filter(|j| j.run > 0 && j.link == page)
            .peekable();
        // GitHub says of a run that waits for another one in its group that it is pending.
        let turn = |j: &Job| matches!(string(j.suite, "status"), Some("PENDING" | "WAITING"));
        let lost = |j: &Job| j.name.is_empty() && !turn(j);
        let cut = |d: &Done| !d.ran && d.took as i64 * 2 >= allowed(&d.key());
        // Where a pull request shows how long one takes, that stands.
        slow.retain(|(it, _)| {
            !times.contains_key(it) && (its_own(it) || train.jobs.contains_key(it))
        });
        Ok(Seen {
            verdict,
            slow: slow.into_iter().map(|(it, s)| (it, s as u64)).collect(),
            spent: late || test.jobs.iter().any(cut),
            jobless: its.peek().is_some() && its.all(lost),
            page,
            row,
            jobs: test.jobs,
            queued: test.queued,
            awaits,
        })
    }
    /// What did not run at all in a `test` that passed, although it had to whoever is aboard: empty if
    /// nothing did.
    fn untold(
        &self,
        own: &Own,
        rules: &Rules,
        train: &Train,
        test: &Outcome,
        flows: &Flows,
    ) -> Option<String> {
        if !test.any {
            return Some(String::new());
        }
        let (event, home) = (own.event(self.src.branch), own.dispatch.as_deref());
        // A job that ran in earlier batches can have nothing to do in this one, unless it never has.
        let fine = |d: &Done| {
            let can = || {
                let jobs = flows.get(&d.file).map(|w| w.named(&d.name, event));
                jobs.is_none_or(|jobs| jobs.iter().any(|job| job.runs != Some(false)))
            };
            d.ran || (train.jobs.contains_key(&d.key()) && can())
        };
        let job = rules.full.iter().find(|name| {
            let its = |d: &&Done| d.answers(name, home);
            !test.jobs.iter().filter(its).any(fine)
        });
        let flow = || {
            rules.flows.iter().find(|name| {
                let its = |d: &&Done| flows.get(&d.file).is_some_and(|w| w.name == **name);
                !test.jobs.iter().filter(its).any(fine)
            })
        };
        job.or_else(flow).cloned()
    }
    /// A job that ran for one of the pull requests in `group`, and not in the test of `tip`, which had
    /// `jobs`.
    pub(super) fn lacking(
        &self,
        own: &Own,
        rules: &Rules,
        group: &Group,
        sources: &SourceMap,
        jobs: &Jobs,
        tip: &str,
    ) -> Option<String> {
        let home = own.dispatch.as_deref();
        let known = |(n, head): &'_ Member| Some((sources.get(n)?, head.clone()));
        // What is asked for by its name is owed, wherever it went.
        let made_up = |name: &str| {
            !rules.lands.job(name) || jobs.iter().any(|d| d.ran && d.answers(name, home))
        };
        for (source, head) in group.members.iter().filter_map(known) {
            for (file, name) in { source.ran.iter() }.filter(|(f, n)| !rules.aside(own, f, n)) {
                // Each of them: nothing tells which one it is. One that failed did its work, and what had
                // to pass made nothing of it.
                let ran = match known_as(jobs, file, name, home).as_slice() {
                    // What another App reports, it need not report on a branch without a pull request.
                    [] => file == OUTSIDE,
                    same => same.iter().all(|d| d.ran || d.failed),
                };
                if !ran
                    && !stood_in(
                        &self.flows(tip).unwrap_or_default(),
                        &rules.lands,
                        file,
                        name,
                        jobs,
                    )
                    && !(made_up(name) && self.gone(own, file, name, jobs, &head, tip))
                {
                    return Some(name.clone());
                }
            }
        }
        None
    }
    /// Whether the workflow `file` has no job `name` any more at `tip`, as it did for a pull request
    /// at `head`.
    fn gone(&self, own: &Own, file: &str, name: &str, jobs: &Jobs, head: &str, tip: &str) -> bool {
        let part = match name.contains(" / ") {
            true => WORKFLOWS.to_owned(), // whichever file has it
            false => format!("{WORKFLOWS}/{file}"),
        };
        let before = self.id_of(head, &part);
        let a_job = file != POSTED && file != OUTSIDE;
        if !a_job || (before.is_some() && before == self.id_of(tip, &part)) {
            return false;
        }
        let Ok(flows) = self.flows(tip) else {
            return false;
        };
        let Some(flow) = flows.get(file) else {
            return true; // nor is it one of GitHub's own, which runs for no batch
        };
        let event = own.event(self.src.branch);
        let ran = |id: &str| {
            let same = |d: &Done| flow.named(&d.name, event).iter().any(|job| job.id == id);
            jobs.iter().any(|d| d.ran && d.file == file && same(d))
        };
        // One that is there has to run, unless it is a value that its matrix lost.
        let there = flow.named(name, event).into_iter();
        { there }.all(|job| !job.open && ran(&job.id))
    }
    /// Whether what a pull request's own runs `reports` is all that a batch of it alone would show, and
    /// all it had to: GitHub takes a job that was skipped for one that passed, and so does a job that
    /// collects how the others went. `flows`: the workflows at its head.
    pub(super) fn whole(&self, own: &Own, rules: &Rules, reports: &Reports, flows: &Flows) -> bool {
        let (event, lands) = (own.event(self.src.branch), &rules.lands);
        let never = |file: &str, name: &str| {
            let jobs = flows.get(file).map_or(vec![], |w| w.named(name, event));
            !jobs.is_empty() && jobs.iter().all(|job| job.runs == Some(false))
        };
        let ran = self.src.ran(lands, reports);
        let job = |name: &String| ran.iter().any(|(_, n)| n == name);
        let flow = |name: &String| {
            let its = |file: &String| flows.get(file).is_some_and(|w| w.name == *name);
            ran.iter().any(|(file, _)| its(file))
        };
        let spared = self.src.spared(lands, reports);
        let mut spared = spared.iter();
        // The others in the runs that have one of those.
        let jobs = self.src.jobs_of(&reports.runs);
        let counts = |j: &&Job| {
            let mut names = lands.names.iter();
            j.run > 0 && names.any(|(kind, name)| self.src.counts(j, *kind, name))
        };
        let runs: BTreeSet<_> = jobs.iter().filter(counts).map(|j| j.run).collect();
        let did = |j: &Job| {
            let same = |o: &&Job| (o.file(), o.name) == (j.file(), j.name);
            jobs.iter().filter(same).any(Job::ran)
        };
        let owed = |j: &&Job| {
            let open = match j.end() {
                Some("SKIPPED") => !did(j) && !never(j.file(), j.name),
                // Of a batch that lit starts, the whole run has to pass.
                _ => own.dispatch.is_some() && !j.ran(),
            };
            open && runs.contains(&j.run) && !rules.aside(own, j.file(), j.name)
        };
        !ran.is_empty()
            && rules.full.iter().all(job)
            && rules.flows.iter().all(flow)
            && spared.all(|(file, name)| rules.aside(own, file, name) || never(file, name))
            && !jobs.iter().any(|j| owed(&j))
            && !self.src.fell(lands, reports)
            && self.src.unfinished(lands, reports, flows).is_none()
    }
}

/// Whether the job `name` of the workflow `file` did nothing but report what one of the same name did
/// that ran. That is how a check that a branch requires passes where a filter for paths leaves out the
/// real one: a second workflow, with the opposite filter, has a job of that name which just passes.
/// `lands`: what has to pass.
fn stood_in(flows: &Flows, lands: &Check, file: &str, name: &str, jobs: &[Done]) -> bool {
    let Some(flow) = flows.get(file).filter(|flow| flow.idle(name)) else {
        return false;
    };
    // Where lit is to ask for a workflow by its name, only one of that name will do.
    let mut asked = lands.names.iter();
    let itself = asked.any(|(kind, n)| *kind == Kind::Workflow && *n == flow.name);
    let called = |file: &str| flows.get(file).is_some_and(|w| w.name == flow.name);
    let stands = |d: &Done| d.ran && d.name == name && (!itself || called(&d.file));
    !jobs.iter().any(|d| d.file == file) && jobs.iter().any(stands)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intake::guard::tests::{part, reports, run, with_sources};
    /// The workflows of a batch: lit's own calls the one that has the tests.
    fn flows(ci: &str) -> Flows {
        let lit = "jobs:\n  test: {uses: $/.github/workflows/ci.yml}\n  land: {needs: [test]}\n";
        let all = [("lit.yml", lit), ("ci.yml", ci)];
        let read = |(file, text): &(&str, &str)| Workflow::read(file, (*text).to_owned());
        let at = |path: &str| {
            let file = local(path)?.strip_prefix(".github/workflows/")?;
            all.iter().find(|(f, _)| *f == file).map(read)
        };
        let mut flows: Flows = all.iter().map(|w| (w.0.to_owned(), read(w))).collect();
        flows.values_mut().for_each(|w| w.follow(&at, &[]));
        flows
    }
    /// A job of the run that lit started on a batch.
    fn job(name: &str, end: &str, all: &str) -> String {
        let one = part(name, end, "20", all);
        one.replace("\"pull_request\"", "\"workflow_dispatch\"")
    }
    /// A job of the workflow `file` that ran for a pull request.
    fn own(file: &str, name: &str, end: &str, at: &str, all: &str) -> String {
        part(name, end, at, all).replace("lit.yml", file)
    }
    fn done(file: &str, name: &str, ran: bool, failed: bool) -> Done {
        Done {
            file: file.into(),
            name: name.into(),
            ran,
            failed,
            took: 0,
        }
    }
    const CI: &str = "jobs:\n  unit: {steps: []}\n  docs: {steps: []}\n  next: {continue-on-error: true}\n  some: {continue-on-error: '${{ matrix.new }}'}\n  title: {steps: []}\n";
    fn here(job: &str, results: &str) -> Here {
        Here {
            run: Some(720),
            workflow: "CI".into(),
            job: job.into(),
            results: results.into(),
            ..Here::default()
        }
    }
    fn test(here: &Here, jobs: &[String]) -> Outcome {
        let mut found = None;
        with_sources(|src| {
            let about = |file: &str, name: &str| (file, name) == ("ci.yml", "title");
            let (lands, flows) = (Check::new(&["workflow:CI"]), flows(CI));
            let test = src.dispatched("lit.yml", here, &lands, &reports(jobs), &flows, about);
            found = Some(test);
        });
        found.unwrap()
    }
    fn said(here: &Here, jobs: &[String]) -> Option<String> {
        let row = test(here, jobs).row?;
        let name = string(&row, "context").unwrap_or("");
        Some(format!("{} {name}", state(&row)).trim().to_owned())
    }
    /// A run that lit starts on a batch counts as a whole.
    #[test]
    fn the_run_of_a_batch_says_what_it_ran_and_since_when() {
        let here = here("land", "");
        let state = |jobs: &[String]| said(&here, jobs);
        assert_eq!(state(&[part("unit", "SUCCESS", "10", "SUCCESS")]), None);
        let good = ["SUCCESS", "IN_PROGRESS"].map(|all| {
            [
                job("test / unit", "SUCCESS", all),
                job("test / docs", "SKIPPED", all),
            ]
        });
        let [good, open] = good;
        assert_eq!(state(&good).as_deref(), Some("SUCCESS"));
        let ran = test(&here, &good);
        let both = [
            done("ci.yml", "docs", false, false),
            done("ci.yml", "unit", true, false),
        ];
        assert_eq!(ran.jobs, both.map(|d| Done { took: 30, ..d }));
        assert!(ran.any && ran.work.is_empty() && !ran.queued);
        assert_eq!(ran.since.as_deref(), Some("2023-11-14T22:20:30Z"));
        // A run whose every job was skipped succeeds, and has tested nothing.
        assert!(!test(&here, &[job("test / unit", "SKIPPED", "SUCCESS")]).any);
        // Another workflow that someone started on the same commit says nothing.
        let other = good.clone().map(|j| j.replace("lit.yml", "other.yml"));
        assert_eq!(state(&other), None);
        // What lit's own job came to says nothing about the batch.
        let mine = [
            job("test / unit", "SUCCESS", "FAILURE"),
            job("land", "FAILURE", "FAILURE"),
        ];
        assert_eq!(state(&mine).as_deref(), Some("SUCCESS"));
        // The run goes on while a job of it may still come, and lit's own is the last to come.
        assert_eq!(state(&open).as_deref(), Some("PENDING"));
        let waits = job("land", "QUEUED", "IN_PROGRESS");
        let [unit, docs] = open.clone();
        assert_eq!(
            state(&[unit.clone(), docs, waits.clone()]).as_deref(),
            Some("SUCCESS")
        );
        let one = |status: &str| {
            let one = job("test / docs", status, "IN_PROGRESS");
            one.replace("22:20:00", "22:25:00")
        };
        let runs = [unit.clone(), one("IN_PROGRESS"), waits];
        assert_eq!(state(&runs).as_deref(), Some("PENDING"));
        // How long one takes counts from when it began, and not at all while it waits.
        let now = |jobs: &[String]| {
            let test = test(&here, jobs);
            (test.work, test.since, test.queued)
        };
        let docs = ("ci.yml/docs".to_owned(), "2023-11-14T22:25:00Z".to_owned());
        assert_eq!(now(&runs), (vec![docs], None, false));
        assert_eq!(now(&[unit, one("QUEUED")]), (vec![], None, true));
        let rests = Some("2023-11-14T22:20:30Z".to_owned());
        assert_eq!(now(&open), (vec![], rests, false));
        // One failure decides at once, and anything but a pass is no pass.
        let red = job("test / unit", "FAILURE", "IN_PROGRESS");
        let state_of = |jobs: &[String]| state(jobs).unwrap();
        assert_eq!(state_of(&[red, open[1].clone()]), "FAILURE test / unit");
        let cut = [
            job("test / unit", "SUCCESS", "CANCELLED"),
            job("test / docs", "CANCELLED", "CANCELLED"),
        ];
        assert_eq!(state_of(&cut), "CANCELLED test / docs");
        // The newest run counts.
        let old = job("test / unit", "FAILURE", "FAILURE").replace("runs/720", "runs/715");
        assert_eq!(state_of(&[good[0].clone(), old]), "SUCCESS");
    }
    /// GitHub shows only the later of two jobs with one name. The run as a whole knows, and so does the
    /// list of its jobs, which lit reads when it runs in it.
    #[test]
    fn a_job_that_does_not_show_still_fails_the_run() {
        let whole = said(&here("", ""), &[job("test / unit", "SUCCESS", "FAILURE")]);
        assert_eq!(whole.as_deref(), Some("FAILURE"));
        let open = [
            job("test / unit", "SUCCESS", "IN_PROGRESS"),
            job("land", "IN_PROGRESS", "IN_PROGRESS"),
        ];
        let mut here = here("land", "");
        for (name, expected) in [
            ("test / unit", "FAILURE test / unit"),
            // These two do not count.
            ("test / title", "SUCCESS"),
            ("test / next", "SUCCESS"),
        ] {
            here.failed = vec![name.into()];
            assert_eq!(said(&here, &open).as_deref(), Some(expected), "{name}");
        }
        here.failed = vec!["test / unit".into()];
        here.run = Some(1);
        assert_eq!(said(&here, &open).as_deref(), Some("SUCCESS"));
    }
    /// GitHub shows a job that may fail as failed, and what waits for it as if it had passed.
    #[test]
    fn a_job_that_may_fail_fails_no_batch() {
        let of = |name: &str, all: &str, results: &str| {
            let jobs = [
                job("test / unit", "SUCCESS", all),
                job(&format!("test / {name}"), "FAILURE", all),
                job(
                    "land",
                    if all == "IN_PROGRESS" { all } else { "SUCCESS" },
                    all,
                ),
            ];
            said(&here("land", results), &jobs).unwrap()
        };
        for (name, all, results, expected) in [
            // Once the run is over, it says so itself.
            ("next", "SUCCESS", "", "SUCCESS"),
            ("some", "SUCCESS", "", "SUCCESS"),
            ("some", "FAILURE", "", "FAILURE test / some"),
            // Before that the file does, or what its jobs came to for the one lit runs in.
            ("next", "IN_PROGRESS", "", "SUCCESS"),
            ("some", "IN_PROGRESS", "", "PENDING"),
            ("some", "IN_PROGRESS", "success skipped", "SUCCESS"),
            (
                "some",
                "IN_PROGRESS",
                "success failure",
                "FAILURE test / some",
            ),
            ("docs", "IN_PROGRESS", "", "FAILURE test / docs"),
            ("title", "IN_PROGRESS", "failure", "SUCCESS"),
            ("title", "FAILURE", "failure", "SUCCESS"),
        ] {
            assert_eq!(of(name, all, results), expected, "{name} {all} {results}");
        }
        // It ran, and nobody who had it with him is owed another try.
        let ran = [job("test / next", "FAILURE", "SUCCESS")];
        let jobs = test(&here("", ""), &ran).jobs;
        let next = done("ci.yml", "next", true, false);
        assert_eq!(jobs, [Done { took: 30, ..next }]);
    }
    /// Pull requests show how long a job takes, and what is at work there for a check.
    #[test]
    fn how_long_things_take_shows_on_pull_requests() {
        with_sources(|src| {
            let theirs = |name: &str, end: &str| {
                let row = part(name, end, "25", end).replace("github-actions", "scanner");
                row.replace("/o/r/actions/workflows/lit.yml", "")
            };
            let jobs = [
                own("ci.yml", "unit", "SUCCESS", "20", "SUCCESS"),
                own("ci.yml", "docs", "FAILURE", "20", "FAILURE"),
                theirs("scan", "SUCCESS"),
            ];
            let slower = own("ci.yml", "unit", "SUCCESS", "21", "SUCCESS");
            let slower = [slower.replace("22:21:30", "22:41:00")];
            let all = [reports(&jobs), reports(&slower)];
            let times = src.times(all.iter(), u64::max);
            let of = |times: &[(&str, u64)]| -> Times {
                times.iter().map(|(k, t)| ((*k).to_owned(), *t)).collect()
            };
            // One that failed can have stopped early, and what another App says counts from the start.
            assert_eq!(times, of(&[("app/scan", 330), ("ci.yml/unit", 1200)]));
            let least = src.times(all.iter(), u64::min);
            assert_eq!(least, of(&[("app/scan", 330), ("ci.yml/unit", 30)]));

            let flows = flows(
                "jobs:\n  build: {steps: []}\n  unit: {needs: [build]}\n  docs: {steps: []}\n",
            );
            let at_work = |check: &[&str], name: &str| {
                let check = Check::new(check).and_required(&[("scan".into(), None)]);
                let jobs = [
                    own("ci.yml", name, "IN_PROGRESS", "20", "IN_PROGRESS"),
                    theirs("scan", "IN_PROGRESS"),
                    theirs("lint", "IN_PROGRESS"),
                ];
                let work = src.at_work(&check, &reports(&jobs), &flows).into_iter();
                work.map(|(job, _)| job).collect::<Vec<_>>().join(" ")
            };
            assert_eq!(at_work(&["job:unit"], "unit"), "ci.yml/unit app/scan");
            // It has to be over before the one that is asked for shows.
            assert_eq!(at_work(&["job:unit"], "build"), "ci.yml/build app/scan");
            assert_eq!(at_work(&["workflow:CI"], "docs"), "ci.yml/docs app/scan");
            let check = Check::new(&["job:build"]).and_required(&[
                ("scan".into(), None),
                ("size".into(), Some(7)),
                ("unit".into(), None),
            ]);
            assert_eq!(src.owed(&check, &all[0]), ["size"]);
        });
    }
    /// Someone else can report on a batch what the branch requires.
    #[test]
    fn what_others_say_about_a_batch_counts() {
        with_sources(|src| {
            let lands = Check::new(&["workflow:CI"]).and_required(&[("scan".into(), None)]);
            let flows = flows(CI);
            let of = |scan: &str, unit: &str| {
                let theirs = run("scan", "COMPLETED", &format!("\"{scan}\""), "10", "push");
                let theirs = theirs
                    .replace("github-actions", "scanner")
                    .replace("/o/r/actions/workflows/lit.yml", "");
                let theirs = match scan {
                    "IN_PROGRESS" => theirs.replace("\"COMPLETED\"", "\"IN_PROGRESS\"").replace(
                        "\"IN_PROGRESS\",\"conclusion\":\"IN_PROGRESS\"",
                        "\"IN_PROGRESS\",\"conclusion\":null",
                    ),
                    _ => theirs,
                };
                let jobs = [job("test / unit", unit, unit), theirs];
                let none = |_: &str, _: &str| false;
                let test = src.dispatched(
                    "lit.yml",
                    &here("", ""),
                    &lands,
                    &reports(&jobs),
                    &flows,
                    none,
                );
                state(&test.row.unwrap()).to_owned()
            };
            assert_eq!(of("SUCCESS", "SUCCESS"), "SUCCESS");
            assert_eq!(of("NEUTRAL", "SUCCESS"), "SUCCESS");
            assert_eq!(of("FAILURE", "SUCCESS"), "FAILURE");
            assert_eq!(of("IN_PROGRESS", "SUCCESS"), "PENDING");
            assert_eq!(of("SUCCESS", "FAILURE"), "FAILURE");
        });
    }
    #[test]
    fn a_job_is_known_by_its_file_or_else_by_its_name() {
        let jobs = [
            done("ci.yml", "test", true, false),
            done("docs.yml", "test", false, false),
            done("", "unit / lint", true, false),
            done("", "more / build", false, false),
            done("lit.yml", "build", true, false),
            done("", "one / e2e", true, false),
            done("lit.yml", "two / e2e", false, false),
            done(POSTED, "test", true, false),
        ];
        let known = |file: &str, name: &str, home| {
            let found = known_as(&jobs, file, name, home).into_iter();
            found.map(Done::key).collect::<Vec<_>>().join(" ")
        };
        let lit = Some("lit.yml");
        assert_eq!(known("docs.yml", "test", lit), "docs.yml/test");
        assert_eq!(known("ci.yml", "lint", lit), "");
        assert_eq!(known("other.yml", "lint", lit), "/unit / lint");
        assert_eq!(known("other.yml", "build", lit), "lit.yml/build");
        assert_eq!(known("other.yml", "int", lit), "");
        assert_eq!(
            known("other.yml", "e2e", lit),
            "/one / e2e lit.yml/two / e2e"
        );
        // On a pull request every workflow shows its own file.
        assert_eq!(known("other.yml", "build", None), "");
        assert_eq!(known(POSTED, "test", lit), "status/test");
    }
    #[test]
    fn the_real_job_does_for_one_that_stands_in_where_a_filter_leaves_it_out() {
        let real = "name: CI\non: {pull_request: {paths: [src/**]}}\njobs:\n  test: {steps: [{run: make}]}\n";
        let other = "name: CI\non: {pull_request: {paths-ignore: [src/**]}}\njobs:\n  test: {steps: [{run: echo}]}\n";
        let of = |other: &str, asked: &str, jobs: &[Done]| {
            let all = [("ci.yml", real), ("skip.yml", other)].into_iter();
            let read = |(file, text): (&str, &str)| {
                (file.to_owned(), Workflow::read(file, text.to_owned()))
            };
            let flows = all.map(read).collect();
            stood_in(&flows, &Check::new(&[asked]), "skip.yml", "test", jobs)
        };
        let there = [done("ci.yml", "test", true, false)];
        for asked in ["job:test", "workflow:CI"] {
            assert!(of(other, asked, &there), "{asked}");
        }
        let renamed = other.replace("name: CI", "name: Documents");
        assert!(of(&renamed, "job:test", &there));
        assert!(!of(&renamed, "workflow:Documents", &there));
        // One that does something has to run itself.
        assert!(!of(&other.replace("echo", "make"), "job:test", &there));
        // One that is there speaks for itself.
        let both = [there[0].clone(), done("skip.yml", "test", false, false)];
        assert!(!of(other, "job:test", &both));
        for jobs in [
            &[][..],
            &[done("ci.yml", "test", false, false)],
            &[done("ci.yml", "lint", true, false)],
        ] {
            assert!(!of(other, "job:test", jobs), "{jobs:?}");
        }
    }
    /// A job that waits for others shows once those are done, and can have the name of one that is
    /// there already.
    #[test]
    fn a_job_still_to_come_under_a_name_that_passed_is_waited_for() {
        with_sources(|src| {
            let of = |text: &str, all: &str| {
                let flow = Workflow::read("ci.yml", text.to_owned());
                let flows = BTreeMap::from([("ci.yml".to_owned(), flow)]);
                let other = own("old.yml", "test", "SUCCESS", "10", "SUCCESS");
                let build = own("ci.yml", "build", "SUCCESS", "11", all);
                let check = Check::new(&["job:test"]);
                let row = src.tested(&check, &reports(&[other, build]), &flows).row;
                state(&row.unwrap()).to_owned()
            };
            let both = "jobs:\n  build: {steps: []}\n  test: {needs: [build]}\n";
            assert_eq!(of(both, "IN_PROGRESS"), "PENDING");
            assert_eq!(of(both, "SUCCESS"), "SUCCESS");
            let never = both.replace("[build]", "[build], if: github.event_name == 'push'");
            assert_eq!(of(&never, "IN_PROGRESS"), "SUCCESS");
            assert_eq!(
                of("jobs:\n  build: {steps: []}\n", "IN_PROGRESS"),
                "SUCCESS"
            );
            // It has shown, whatever else its run still does.
            let shown = "jobs:\n  one: {name: build}\n  two: {needs: [one]}\n";
            let check = Check::new(&["job:build"]);
            let flows = BTreeMap::from([(
                "ci.yml".to_owned(),
                Workflow::read("ci.yml", shown.to_owned()),
            )]);
            let build = reports(&[own("ci.yml", "build", "SUCCESS", "11", "IN_PROGRESS")]);
            let row = src.tested(&check, &build, &flows).row.unwrap();
            assert_eq!(state(&row), "SUCCESS");
        });
    }
    #[test]
    fn a_check_about_the_pull_request_takes_no_run_down_with_it() {
        with_sources(|src| {
            let jobs = |unit: &str, title: &str, all: &str| {
                let jobs = [
                    own("ci.yml", "unit", unit, "10", all),
                    own("ci.yml", "title", title, "10", all),
                    own("more.yml", "title", "SUCCESS", "10", "SUCCESS"),
                ];
                let about = |file: &str, name: &str| (file, name) == ("ci.yml", "title");
                let rest = src.without(&reports(&jobs), &flows(CI), about);
                let said = src.says(&Check::new(&["workflow:CI"]), &rest).unwrap();
                assert_eq!(rest.runs.len(), 2);
                state(&said).to_owned()
            };
            assert_eq!(jobs("SUCCESS", "FAILURE", "FAILURE"), "SUCCESS");
            assert_eq!(jobs("FAILURE", "FAILURE", "FAILURE"), "FAILURE");
            assert_eq!(jobs("CANCELLED", "SUCCESS", "CANCELLED"), "CANCELLED");
            assert_eq!(jobs("SUCCESS", "FAILURE", "IN_PROGRESS"), "PENDING");
        });
    }
}
