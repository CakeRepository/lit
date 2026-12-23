//! lit's own merge queue (`--queue lit`), for a branch without GitHub's. Batches fly as a train: each
//! is built and tested on top of the one ahead, and lands as the exact tree that passed. Only the
//! merging, the blame and the notes are shared with the batches that go through GitHub's queue.
//!
//! One commit (`lit/train/BRANCH`) records everything lit has to remember. A step reads the branch,
//! that record, the checks and the pull requests, changes one thing and is over; the next starts
//! from fresh reads. So a pass that dies anywhere is simply picked up by the next one, and of two
//! passes at once the slower one's push is refused.
mod judge;
use super::*;
use crate::workflow::{expression::Event, goes_by, stands_for, Workflow};
use coordinator::{pause, RETURNED};
use guard::{approved, batch_name, manifest, passed, Check, Kind, Reports, OUTSIDE};
pub(super) use judge::Flows;
use judge::{Elsewhere, Jobs, Seen, Verdict};

/// Seconds after which a test that was asked for and does not show is asked for again.
const SHOWS: i64 = 180;
/// Seconds without any sign of it after which a workflow does not run for a pull request.
const ABSENT: i64 = 90;
/// Seconds without any sign of it after which something must be wrong with the setup.
const SILENT: i64 = 600;
/// Seconds between attempts while something is wrong that lit cannot fix.
const RETRY: i64 = 1800;
/// Seconds after which lit tests again whether the branch by itself still fails. Each time it does, the
/// next look is twice as far away, up to eight times this.
const RECHECK: i64 = 3600;
/// Seconds after which lit tries again whether a check reports that every batch went without.
const MISSED: i64 = 21_600;
/// The longest that something may go on. GitHub ends a job after 6 hours.
const PATIENCE: u64 = 23_400;
/// The most likely the flights in the air may be to go red for `--stack-depth auto` to add one.
const RED_LIMIT: f64 = 0.25;
/// The most flights `--stack-depth auto` has behind the first.
const BEHIND: usize = 2;
/// The most flights it has behind a flight of suspects, of which every other one fails.
const BEHIND_SUSPECTS: usize = 2;
/// Red flights alone after which a pull request goes back to its author.
const REDS: u64 = 2;
/// Flights without an answer after which lit stops asking the same question.
const VOIDS: u64 = 2;
/// A pull request that has left this many flights boards the next once its own checks have passed.
const LEAVES: u64 = 2;
/// Batches in a row that a push by someone else threw away, after which lit speaks up.
const MOVES: u64 = 3;
/// The times that lit remembers of each check that somebody else reports.
const KNOWN: usize = 5;
/// Branches of batches that are over which lit keeps in mind.
const SWEEPS: usize = 50;
/// Names of jobs that lit keeps in mind.
const NAMES: usize = 500;
/// Seconds between looks at pull requests of which GitHub does not know yet whether they may land.
const SETTLING: [u64; 9] = [2, 3, 5, 10, 20, 30, 30, 30, 30];
/// The rules of a branch that lit reads itself, or that say nothing about a pull request.
const READ: [&str; 8] = [
    "required_status_checks",
    "merge_queue",
    "required_linear_history",
    "update",
    "pull_request",
    "creation",
    "deletion",
    "non_fast_forward",
];
/// Those of the others that hold back no pull request that is there.
const OPEN: [&str; 6] = [
    "copilot_code_review",
    "file_extension_restriction",
    "file_path_restriction",
    "max_file_path_length",
    "max_file_size",
    "tag_name_pattern",
];
/// How the comments begin that say why lit does not land a pull request, that it does again, and
/// that it has nothing to do with it any more.
const HELD: &str = "lit does not land this pull request yet";
const FREED: &str = "lit has this pull request in line again";
const DONE: &str = "lit is done with this pull request";
const LANDED: &str = "it has landed";
/// Where a repository keeps its workflows.
const WORKFLOWS: &str = ".github/workflows";
/// What GitHub knows of a pull request and lit does not.
const BLOCKED: &str = "its checks passed, but GitHub still blocks it. The box at the end of its page says which rule is missing";
/// Why a pull request stays on the ground that failed on top of a branch which fails too.
const BROKEN: &str = "the branch fails by itself";
/// How GitHub refuses a change of a workflow by a token without the right to make one.
const WITHHELD: &str = "refusing to allow";
/// Why lit cannot land what changes one then.
const BY_HAND: &str =
    "it changes a workflow file, which lit's token may not push. Merge it by hand";
/// What lit reads of a pull request besides the fields every mode needs.
const EXTRA: &str = concat!(" updatedAt labels(first:100){nodes{name}} labelings:timelineItems(last:30,itemTypes:[LABELED_EVENT,UNLABELED_EVENT]){nodes{__typename ... on LabeledEvent{createdAt label{name}} ... on UnlabeledEvent{createdAt label{name}}}} timelineItems(first:1,itemTypes:[BASE_REF_CHANGED_EVENT,BASE_REF_FORCE_PUSHED_EVENT]){nodes{__typename}} commits(last:1){nodes{commit{associatedPullRequests(first:20){nodes{number state headRefOid}} statusCheckRollup{contexts(first:100){...LitJobs}} ", guard::suites!(""), "}}}");

/// How a batch that passed gets onto the branch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Land {
    /// lit pushes the tested commit.
    Push,
    /// GitHub merges each pull request, with a merge commit or squashed.
    Merge,
    Squash,
}
pub(super) struct Own {
    pub land: Land,
    /// The workflow that tests a batch when lit starts it on the batch's branch. Without one, lit
    /// opens a pull request for the batch.
    pub dispatch: Option<String>,
    /// Batch pull requests whose own check still runs when no other is ready.
    pub early: bool,
    /// Flights behind the first; None for as many as pays (`auto`).
    pub behind: Option<usize>,
    /// Workflows to start on the branch after a landing.
    pub after: Vec<String>,
    /// Checks that are about a pull request itself, such as its title. A batch goes without them.
    pub pull_checks: Vec<String>,
}
impl Own {
    /// Whether the check `name` of the workflow `file`, as a pull request shows it, is one of those.
    /// The file is empty where only the name counts.
    fn about_pull(&self, file: &str, name: &str) -> bool {
        let mut said = self.pull_checks.iter();
        said.any(|said| stands_for(said, file, name))
    }
    /// Whether one of them says so of the check `name` that the branch requires: `*` can stand for
    /// others that nobody thought of.
    fn lifts(&self, name: &str) -> bool {
        let said = self.pull_checks.iter().filter(|said| !said.contains('*'));
        { said }.any(|said| stands_for(said, "", name))
    }
}
/// What the branch's own rules and lit's options ask of a commit.
struct Rules {
    /// Of a pull request's head.
    boards: Check,
    /// Of what lands.
    lands: Check,
    /// The names of the full test, where the pull requests' own check is another: nothing but a
    /// batch shows whether it runs at all. First the jobs and statuses, then whole workflows.
    full: Vec<String>,
    flows: Vec<String>,
    /// What lit was told to ask for that anybody may report (`check:NAME`).
    others: Vec<String>,
    /// Only some may update the branch: GitHub then shows every pull request as blocked.
    closed: bool,
    /// There are none, so nothing that lit does not see can keep a pull request from landing.
    none: bool,
    /// Some of them lit cannot read, and has to take from what GitHub says of a pull request.
    hidden: bool,
}
impl Rules {
    /// Whether the check `name` of the workflow `file` is about a pull request itself. One that a batch
    /// has to pass by its name is not, whatever a `*` stands for.
    fn aside(&self, own: &Own, file: &str, name: &str) -> bool {
        let mut names = self.lands.names.iter();
        let asked = |(kind, n): &(Kind, String)| *kind != Kind::Workflow && n == name;
        own.about_pull(file, name) && !names.any(asked)
    }
}

/// Jobs of a test, each as `Done::key` has it.
type Names = BTreeSet<String>;
/// The seconds that each of them takes.
type Times = BTreeMap<String, u64>;
/// How long the jobs took that ran for the pull requests in line: each at most, and at least.
struct Took {
    most: Times,
    least: Times,
}

/// Pull requests that fly together, and how their flights went.
#[derive(Clone, Debug, Default, PartialEq)]
struct Group {
    members: Vec<Member>,
    reds: u64,
    voids: u64,
    /// What failed in their last flight, as far as that shows.
    failed: Names,
    /// It is grounded until lit knows that the branch by itself is sound. Then this comment sends
    /// it back to its author.
    accused: String,
    /// Since when.
    at: String,
}
#[derive(Clone, Debug, Default, PartialEq)]
struct Flight {
    group: Group,
    base: String,
    tip: String,
    started: String,
    /// When its test was asked for last, and how often.
    asked: String,
    asks: u64,
    /// Its pull requests were in a flight that failed.
    suspect: bool,
}
/// A pull request that stays on the ground at this head.
#[derive(Clone, Debug, Default, PartialEq)]
struct Held {
    head: String,
    why: String,
    at: String,
    /// It went back to its author, and stays there until a push, or until someone takes the label
    /// off. Any other is tried again after a while.
    returned: bool,
    /// The comment that still has to be posted.
    note: String,
    /// It waits until the tests of batches are set up another way than this (see `setup`).
    setup: String,
    /// The job of its own that its batch went without.
    job: String,
}
/// A pull request without an answer of its own check at this head.
#[derive(Clone, Debug, Default, PartialEq)]
struct Quiet {
    head: String,
    /// When lit first saw that.
    first: String,
    /// Since when nothing runs there that could still answer; empty while something does.
    since: String,
}
/// The branch fails its test by itself.
#[derive(Clone, Debug, Default, PartialEq)]
struct Broken {
    commit: String,
    /// When the test first failed and when it last did, and how often.
    first: String,
    at: String,
    reds: u64,
    /// The jobs that failed there, and those that passed all the same.
    fails: Names,
    passes: Names,
    /// The commit that the test compared it with (see `control`). The next one has to do the same.
    since: String,
}
impl Broken {
    /// Seconds for which it stands what the last test said.
    fn stands(&self) -> i64 {
        RECHECK << self.reds.saturating_sub(REDS).min(3)
    }
}
/// What the branch has passed.
#[derive(Clone, Debug, Default, PartialEq)]
struct Proof {
    /// The commit on the branch, what that holds, and when it passed.
    commit: String,
    tree: String,
    at: String,
    /// The jobs that passed there. One that a workflow skipped for having nothing to do is among them
    /// if it passed before.
    jobs: Names,
}
/// Everything lit remembers between two steps.
#[derive(Clone, Debug, Default, PartialEq)]
struct Train {
    flights: Vec<Flight>,
    /// Groups from failed flights, in the order they fly again.
    suspects: Vec<Group>,
    /// The branch as it is, under test: nobody goes back for what the branch does by itself.
    control: Option<Flight>,
    /// Someone should look at the branch by itself: something failed on it that nobody tested, or
    /// part of a batch landed.
    doubt: bool,
    /// The commit at which the branch failed that test.
    broken: Option<Broken>,
    /// The newest commit on the branch of which lit knows that it passes. Others can have pushed since.
    proven: Option<Proof>,
    /// Pull requests sent back since a flight last passed.
    streak: u64,
    held: BTreeMap<u64, Held>,
    quiet: BTreeMap<u64, Quiet>,
    /// The jobs that ran in the tests of batches, and how long each took at most of late.
    jobs: Times,
    /// How long it took of late until somebody else had reported what pull requests need.
    waits: BTreeMap<String, Vec<u64>>,
    /// Batches in a row that others threw away by pushing to the branch.
    moves: u64,
    /// How many flights each pull request has left in the air, with all that flew behind it.
    left: BTreeMap<u64, u64>,
    /// The comment on each pull request that lit holds, and what it says.
    notes: BTreeMap<u64, (u64, String)>,
    /// The comments that say lit is done with one that did not land: it can come back.
    ended: BTreeMap<u64, u64>,
    /// What landed last: GitHub can take a moment to close it.
    landed: Vec<Member>,
    /// The decayed share of pull requests that were sent back.
    red: Value,
    /// Seconds the test of a batch takes.
    took: u64,
    /// When the newest one that is over was asked for.
    over: String,
    /// A suspect flew last: a fresh batch is next.
    fresh_next: bool,
    /// Workflows still to be started on the branch.
    owed: Vec<String>,
    /// The workflow and the job lit runs in, for a pass that runs anywhere else.
    home: Option<(String, String)>,
    /// Batch branches to delete.
    sweep: BTreeMap<String, Swept>,
    /// A rule keeps them from being deleted. lit tries again then.
    stay: String,
}
#[derive(Clone, Debug, Default, PartialEq)]
struct Swept {
    tip: String,
    /// When to delete it.
    due: String,
    /// Its batch did not land: whatever still runs on it is for nothing.
    dropped: bool,
}

fn count(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(|n| n.number().ok()).unwrap_or(0)
}
fn text(v: &Value, k: &str) -> String {
    string(v, k).unwrap_or("").to_owned()
}
fn flag(v: &Value, k: &str) -> bool {
    v.get(k).is_some_and(Value::truthy)
}
fn short(oid: &str) -> &str {
    &oid[..oid.len().min(12)]
}
fn list(m: &[Member]) -> String {
    let numbers: Vec<_> = m.iter().map(|(n, _)| format!("#{n}")).collect();
    numbers.join(", ")
}
/// Seconds from `then` to `now`; a time that is missing is long ago.
fn since(then: &str, now: &str) -> i64 {
    seconds(then, now).unwrap_or(i64::MAX)
}
fn words<T: FromIterator<String>>(v: &Value, k: &str) -> Result<T> {
    let words = span(v, k)?;
    words.iter().map(|w| Ok(w.string()?.to_owned())).collect()
}
fn times(v: &Value, k: &str) -> Result<Times> {
    let Some(rows) = v.get(k) else {
        return Ok(Times::new());
    };
    let rows = rows.object()?.iter();
    rows.map(|(key, n)| Ok((key.clone(), n.number()?)))
        .collect()
}
/// Seconds that something may go on which took so long at most, before lit takes it for one that
/// never ends. What it has not seen to the end yet gets all the time that GitHub gives a job.
fn enough(took: Option<&u64>) -> i64 {
    took.map_or(PATIENCE, |took| (took * 4).clamp(3600, PATIENCE)) as i64
}
fn listed<'a>(words: impl IntoIterator<Item = &'a String>) -> Value {
    let words = words.into_iter().map(|w| w.as_str().into());
    Value::Array(words.collect())
}
/// The time so many seconds after `at`.
fn later(at: &str, seconds: i64) -> Result<String> {
    let time = date(at)?.checked_add(jiff::SignedDuration::from_secs(seconds));
    Ok(crate::footprint::cache::iso(
        time.map_err(|e| e.to_string())?,
    ))
}
fn object_of(entries: Vec<(&str, Value)>) -> Value {
    let kept = entries.into_iter().filter(|(_, v)| v.truthy());
    Value::Object(kept.map(|(k, v)| (k.to_owned(), v)).collect())
}
fn numbered<T>(v: &Value, k: &str, read: impl Fn(&Value) -> Result<T>) -> Result<BTreeMap<u64, T>> {
    let mut found = BTreeMap::new();
    if let Some(entries) = v.get(k) {
        for (n, row) in entries.object()? {
            found.insert(n.parse().map_err(|_| "Invalid PR number")?, read(row)?);
        }
    }
    Ok(found)
}

impl Group {
    fn of(members: Vec<Member>) -> Self {
        Self {
            members,
            ..Self::default()
        }
    }
    fn read(v: &Value) -> Result<Self> {
        Ok(Self {
            members: members(v.field("members")?)?,
            reds: count(v, "reds"),
            voids: count(v, "voids"),
            failed: words(v, "failed")?,
            accused: text(v, "accused"),
            at: text(v, "at"),
        })
    }
    fn write(&self) -> Vec<(&'static str, Value)> {
        vec![
            ("members", rows(&self.members)),
            ("reds", self.reds.into()),
            ("voids", self.voids.into()),
            ("failed", listed(&self.failed)),
            ("accused", self.accused.as_str().into()),
            ("at", self.at.as_str().into()),
        ]
    }
    fn accuse(&mut self, why: String, now: &str) {
        self.accused = why;
        self.at = now.to_owned();
    }
    fn grounded(&self) -> bool {
        !self.accused.is_empty()
    }
    /// Accused because its test gives no answer.
    fn silent(&self) -> bool {
        self.grounded() && self.voids >= VOIDS
    }
}
impl Flight {
    fn read(v: &Value) -> Result<Self> {
        let flight = Self {
            group: Group::read(v)?,
            base: text(v, "base"),
            tip: text(v, "tip"),
            started: text(v, "started"),
            asked: text(v, "asked"),
            asks: count(v, "asks"),
            suspect: flag(v, "suspect"),
        };
        if !guard::oid(&flight.base) || !guard::oid(&flight.tip) {
            return Err(hold("Invalid flight"));
        }
        Ok(flight)
    }
    fn write(&self) -> Value {
        let mut entries = self.group.write();
        entries.extend([
            ("base", self.base.as_str().into()),
            ("tip", self.tip.as_str().into()),
            ("started", self.started.as_str().into()),
            ("asked", self.asked.as_str().into()),
            ("asks", self.asks.into()),
            ("suspect", Value::Bool(self.suspect)),
        ]);
        let mut row = object_of(entries);
        if self.group.members.is_empty() {
            row = with(&row, "members", rows(&[])).unwrap_or(row);
        }
        row
    }
    /// The branch its test runs on, without `refs/heads/`.
    fn branch(&self, own: &Own, target: &str) -> String {
        match own.dispatch {
            Some(_) => format!("lit/flight/{target}/{}", self.tip),
            None => batch_name(&self.base, &self.tip),
        }
    }
}
impl Train {
    fn read(v: &Value) -> Result<Self> {
        if string(v, "queue") != Some("lit") {
            return Err(hold("Not a record of lit's own queue"));
        }
        let flights = |k: &str| {
            span(v, k)?
                .iter()
                .map(Flight::read)
                .collect::<Result<Vec<_>>>()
        };
        let broken = |b: &Value| -> Result<Broken> {
            Ok(Broken {
                commit: text(b, "commit"),
                first: text(b, "first"),
                at: text(b, "at"),
                reds: count(b, "reds"),
                fails: words(b, "fails")?,
                passes: words(b, "passes")?,
                since: text(b, "since"),
            })
        };
        let proof = |p: &Value| -> Result<Proof> {
            Ok(Proof {
                commit: text(p, "commit"),
                tree: text(p, "tree"),
                at: text(p, "at"),
                jobs: words(p, "jobs")?,
            })
        };
        Ok(Self {
            flights: flights("flights")?,
            suspects: span(v, "suspects")?
                .iter()
                .map(Group::read)
                .collect::<Result<_>>()?,
            control: v.get("control").map(Flight::read).transpose()?,
            doubt: flag(v, "doubt"),
            broken: v.get("broken").map(broken).transpose()?,
            proven: v.get("proven").map(proof).transpose()?,
            streak: count(v, "streak"),
            held: numbered(v, "held", |h| {
                Ok(Held {
                    head: text(h, "head"),
                    why: text(h, "why"),
                    at: text(h, "at"),
                    returned: flag(h, "returned"),
                    note: text(h, "note"),
                    setup: text(h, "setup"),
                    job: text(h, "job"),
                })
            })?,
            quiet: numbered(v, "quiet", |q| {
                Ok(Quiet {
                    head: text(q, "head"),
                    first: text(q, "first"),
                    since: text(q, "since"),
                })
            })?,
            jobs: times(v, "jobs")?,
            waits: v.get("waits").map_or(Ok(BTreeMap::new()), |rows| {
                let rows = rows.object()?.iter();
                let known = |times: &Value| -> Result<Vec<u64>> {
                    { times.array()?.iter() }.map(|t| Ok(t.number()?)).collect()
                };
                rows.map(|(name, times)| Ok((name.clone(), known(times)?)))
                    .collect::<Result<_>>()
            })?,
            moves: count(v, "moves"),
            left: numbered(v, "left", |n| Ok(n.number()?))?,
            notes: numbered(v, "notes", |n| Ok((count(n, "id"), text(n, "why"))))?,
            ended: numbered(v, "ended", |n| Ok(n.number()?))?,
            landed: v.get("landed").map_or(Ok(vec![]), members)?,
            red: v.get("red").cloned().unwrap_or(Value::Null),
            took: count(v, "took"),
            over: text(v, "over"),
            fresh_next: flag(v, "fresh_next"),
            owed: words(v, "owed")?,
            home: v.get("home").map(|h| (text(h, "workflow"), text(h, "job"))),
            sweep: v.get("sweep").map_or(Ok(BTreeMap::new()), |rows| {
                let rows = rows.object()?.iter();
                Ok::<_, String>(
                    rows.map(|(branch, r)| {
                        let swept = Swept {
                            tip: text(r, "tip"),
                            due: text(r, "due"),
                            dropped: flag(r, "dropped"),
                        };
                        (branch.clone(), swept)
                    })
                    .collect(),
                )
            })?,
            stay: text(v, "stay"),
        })
    }
    fn write(&self) -> Value {
        let keyed = |rows: Vec<(String, Value)>| Value::Object(rows.into_iter().collect());
        let flights = self.flights.iter().map(Flight::write).collect();
        let suspects = self.suspects.iter().map(|g| object_of(g.write())).collect();
        let held = self.held.iter().map(|(n, h)| {
            let row = object_of(vec![
                ("head", h.head.as_str().into()),
                ("why", h.why.as_str().into()),
                ("at", h.at.as_str().into()),
                ("returned", Value::Bool(h.returned)),
                ("note", h.note.as_str().into()),
                ("setup", h.setup.as_str().into()),
                ("job", h.job.as_str().into()),
            ]);
            (n.to_string(), row)
        });
        let quiet = self.quiet.iter().map(|(n, q)| {
            let row = object_of(vec![
                ("head", q.head.as_str().into()),
                ("first", q.first.as_str().into()),
                ("since", q.since.as_str().into()),
            ]);
            (n.to_string(), row)
        });
        let left = self
            .left
            .iter()
            .map(|(n, times)| (n.to_string(), (*times).into()));
        let jobs = self.jobs.iter().map(|(job, t)| (job.clone(), (*t).into()));
        let waits = self.waits.iter().map(|(name, times)| {
            let times = times.iter().map(|t| (*t).into());
            (name.clone(), Value::Array(times.collect()))
        });
        let notes = self.notes.iter().map(|(n, (id, why))| {
            let row = [("id", (*id).into()), ("why", why.as_str().into())];
            (n.to_string(), object(row))
        });
        let ended = self.ended.iter();
        let ended = ended.map(|(n, id)| (n.to_string(), (*id).into()));
        let sweep = self.sweep.iter().map(|(branch, s)| {
            let row = [
                ("tip", s.tip.as_str().into()),
                ("due", s.due.as_str().into()),
                ("dropped", Value::Bool(s.dropped)),
            ];
            (branch.clone(), object(row))
        });
        let broken = self.broken.as_ref().map_or(Value::Null, |b| {
            object([
                ("commit", b.commit.as_str().into()),
                ("first", b.first.as_str().into()),
                ("at", b.at.as_str().into()),
                ("reds", b.reds.into()),
                ("fails", listed(&b.fails)),
                ("passes", listed(&b.passes)),
                ("since", b.since.as_str().into()),
            ])
        });
        let proven = self.proven.as_ref().map_or(Value::Null, |p| {
            object([
                ("commit", p.commit.as_str().into()),
                ("tree", p.tree.as_str().into()),
                ("at", p.at.as_str().into()),
                ("jobs", listed(&p.jobs)),
            ])
        });
        let home = self.home.as_ref().map_or(Value::Null, |(workflow, job)| {
            object([
                ("workflow", workflow.as_str().into()),
                ("job", job.as_str().into()),
            ])
        });
        object_of(vec![
            ("queue", "lit".into()),
            ("home", home),
            ("flights", Value::Array(flights)),
            ("suspects", Value::Array(suspects)),
            (
                "control",
                self.control.as_ref().map_or(Value::Null, Flight::write),
            ),
            ("doubt", Value::Bool(self.doubt)),
            ("broken", broken),
            ("proven", proven),
            ("streak", self.streak.into()),
            ("held", keyed(held.collect())),
            ("quiet", keyed(quiet.collect())),
            ("jobs", keyed(jobs.collect())),
            ("waits", keyed(waits.collect())),
            ("moves", self.moves.into()),
            ("left", keyed(left.collect())),
            ("notes", keyed(notes.collect())),
            ("ended", keyed(ended.collect())),
            ("landed", rows(&self.landed)),
            ("red", self.red.clone()),
            ("took", self.took.into()),
            ("over", self.over.as_str().into()),
            ("fresh_next", Value::Bool(self.fresh_next)),
            ("owed", listed(&self.owed)),
            ("sweep", keyed(sweep.collect())),
            ("stay", self.stay.as_str().into()),
        ])
    }
    /// Every pull request that a flight or a suspect group names.
    fn known(&self) -> BTreeSet<u64> {
        let flights = self.flights.iter().map(|f| &f.group);
        let groups = flights.chain(&self.suspects);
        groups
            .flat_map(|g| g.members.iter().map(|(n, _)| *n))
            .collect()
    }
    /// The pull requests that wait until lit knows that the branch by itself is sound.
    fn grounded(&self) -> Vec<Member> {
        let groups = self.suspects.iter().filter(|g| g.grounded());
        groups.flat_map(|g| g.members.clone()).collect()
    }
    /// Takes flight `from` and all behind it, which were built on it, out of the air.
    fn ground(&mut self, from: usize, own: &Own, branch: &str, now: &str) -> Vec<Flight> {
        let down: Vec<_> = self.flights.drain(from..).collect();
        for f in down.iter().filter(|f| f.asks > 0) {
            self.drop_branch(f, own, branch, now);
        }
        down
    }
    /// The test of `flight` does not matter any more.
    fn drop_branch(&mut self, flight: &Flight, own: &Own, branch: &str, now: &str) {
        let swept = Swept {
            tip: flight.tip.clone(),
            due: now.to_owned(),
            dropped: true,
        };
        self.sweep.insert(flight.branch(own, branch), swept);
    }
    /// Each half of `group` flies next, before the other suspects.
    fn split(&mut self, group: &Group, voids: u64) {
        let (a, b) = group.members.split_at(group.members.len() / 2);
        for half in [b, a] {
            let half = Group {
                voids,
                ..Group::of(half.to_vec())
            };
            self.suspects.insert(0, half);
        }
    }
    /// The groups that were suspects before `down` flew fly again first, as they were. Fresh pull
    /// requests need no record: they are still labelled.
    fn requeue(&mut self, down: Vec<Flight>) {
        let mut groups: Vec<_> = down
            .into_iter()
            .filter(|f| f.suspect)
            .map(|f| f.group)
            .collect();
        groups.append(&mut self.suspects);
        self.suspects = groups;
    }
    /// The branch moved, or passes again. If it was what failed, nothing is left of what it held up:
    /// these are as good as new. Otherwise one more failure on it settles it for each. One whose test
    /// never ends stays where it is until the branch by itself has passed: that it failed explains no
    /// test without an answer.
    fn forgive(&mut self) {
        if let Some(broken) = self.broken.take() {
            let answers = !broken.fails.is_empty();
            self.suspects
                .retain(|g| !g.grounded() || answers && g.silent());
        }
        for g in &mut self.suspects {
            if g.grounded() && !g.silent() {
                g.accuse(String::new(), "");
                g.reds = REDS - 1;
            }
        }
    }
    /// Remembers which jobs ran in the test of a batch, and for how long.
    fn learn(&mut self, jobs: &Jobs) {
        for job in jobs.iter().filter(|job| job.ran) {
            let known = self.known_time(job.key());
            *known = job.took.max(*known * 4 / 5);
        }
    }
    /// Remembers how long it took until somebody else had reported each of these.
    fn heed(&mut self, took: &Times) {
        for (name, seconds) in took {
            let known = self.waits.entry(name.clone()).or_default();
            known.push(*seconds);
            if known.len() > KNOWN {
                known.remove(0);
            }
        }
    }
    /// How long somebody else takes at least to report `name`, as a rule: one in five may be quicker.
    fn usual(&self, name: &str) -> Option<u64> {
        let mut known = self.waits.get(name)?.clone();
        known.sort_unstable();
        known.get(known.len() / 4).copied()
    }
    /// What somebody else will report about a pull request only long after the test of a batch that
    /// took off now is over, if it takes as long as it does as a rule, and how long that is.
    fn too_soon<'s>(&self, theirs: &'s Elsewhere, now: &str) -> Option<(&'s str, u64)> {
        let gone = match theirs.first.as_str() {
            "" => 0,
            first => since(first, now),
        };
        let least = self.took as i64 + SILENT / 2;
        let left =
            { theirs.owed.iter() }.filter_map(|name| Some((name.as_str(), self.usual(name)?)));
        let mut late = left.filter(|(_, usual)| self.took > 0 && *usual as i64 - gone > least);
        late.next()
    }
    /// lit has given up on these, and nothing shows how long they take: from now on they get twice
    /// the time they had.
    fn slower(&mut self, slow: &[(String, u64)]) {
        for (job, seconds) in slow {
            let known = self.known_time(job.clone());
            *known = (seconds / 2).max(*known);
        }
    }
    fn known_time(&mut self, job: String) -> &mut u64 {
        if self.jobs.len() >= NAMES && !self.jobs.contains_key(&job) {
            self.jobs.clear(); // some name themselves after what they test
        }
        self.jobs.entry(job).or_default()
    }
    /// Whether the branch, which holds `tree`, passed not long ago what `failed` for someone; all of
    /// its test, if nobody can say what that was. One that collects how the others went passes where
    /// these were skipped, so of a proof each of them has to be there. Where the branch fails by
    /// itself, whatever still passes there is enough.
    fn sure(&self, tree: &str, failed: &Names, now: &str) -> bool {
        let (at, stands, sure) = match (&self.broken, &self.proven) {
            (Some(b), _) => (&b.at, b.stands(), !failed.is_disjoint(&b.passes)),
            (None, Some(p)) => {
                let sure = p.tree == tree && failed.is_subset(&p.jobs);
                (&p.at, RECHECK, sure)
            }
            (None, None) => return false,
        };
        sure && since(at, now) < stands
    }
    /// The branch passed as `proof` says. Jobs that had nothing to do there pass as they did before if
    /// nobody else changed it since: `base` is what it held ahead of this. What says less than the
    /// last proof is none: someone pushed, and nobody has tested all of that.
    fn prove(&mut self, mut proof: Proof, base: &str) {
        if let Some(before) = self.proven.take().filter(|p| p.jobs.len() < NAMES) {
            if before.tree == base {
                proof.jobs.extend(before.jobs.iter().cloned());
            }
            if !before.jobs.is_subset(&proof.jobs) {
                self.proven = Some(before);
                return;
            }
        }
        self.proven = Some(proof);
    }
    /// The branch holds something new, and the workflows that go with that are due.
    fn owe(&mut self, own: &Own) {
        for w in &own.after {
            if !self.owed.contains(w) {
                self.owed.push(w.clone());
            }
        }
    }
    /// Seconds that `job` may take before lit stops waiting for it. `others`: how long it took where
    /// it ran for a pull request.
    fn allows(&self, job: &str, others: &Times) -> i64 {
        enough(self.jobs.get(job).max(others.get(job)))
    }
    /// The same for the test of a batch as a whole.
    fn patience(&self) -> i64 {
        enough(Some(&self.took).filter(|took| **took > 0))
    }
    /// The same for a pull request's own check that has been open since `began` and is not at work. As
    /// long as no test of a batch that was asked for later is over either, GitHub can be short of
    /// runners for all.
    fn bears(&self, began: &str) -> i64 {
        match !self.over.is_empty() && since(began, &self.over) > 0 {
            true => self.patience(),
            false => PATIENCE as i64,
        }
    }
    fn tally(&mut self, returned: usize, tested: usize) -> Result<()> {
        let row = object([("red", self.red.clone())]);
        if let Some(red) = split::counted(&row, returned, tested)?.get("red") {
            self.red = red.clone();
        }
        Ok(())
    }
}

/// Where a pull request stands.
#[derive(Clone, Debug, PartialEq)]
enum Standing {
    /// Fit to land, and since when its own check has passed.
    Ready(String),
    /// Only a check of its own that still runs is missing.
    Waiting,
    /// No check of its own has shown up yet, and what is wrong if none does.
    Silent(String),
    /// Its checks passed, but GitHub has yet to say that it may land, and what is wrong if it never
    /// does.
    Doubtful(String),
    /// Not until someone does something. `true`: GitHub's page of the pull request does not show it.
    Out(String, bool),
}
struct Source {
    head: String,
    branch: String,
    author: String,
    standing: Standing,
    /// The jobs behind the check of a landing that really ran for it.
    ran: guard::Ran,
    /// All that was reported about its head.
    reports: Reports,
    /// What passed on its head is what would land if the branch is part of it.
    alone: bool,
    /// Its checks passed, and GitHub has not worked out yet whether the branch's rules let it land.
    unsure: bool,
    /// What somebody else has to report about it.
    theirs: Elsewhere,
    /// What it waits for can take any time (see `lags`).
    lags: Option<(String, Lag)>,
    /// One of its own runs can still show that it fails, and that will not take long.
    tells: bool,
}
/// Why nobody can say when what a pull request waits for is there.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lag {
    /// Nothing has happened for a while: it waits for a runner, for its turn or for somebody else.
    Rests,
    /// A job of its own has been at work for twice as long as ever before.
    Hangs,
    /// Somebody else takes far longer for it than as a rule.
    Late,
}
impl Source {
    fn ready(&self) -> bool {
        matches!(self.standing, Standing::Ready(_))
    }
    /// Nothing that lit hears of ends this wait: it has to look again.
    fn settling(&self) -> bool {
        self.unsure || matches!(self.standing, Standing::Silent(_) | Standing::Doubtful(_))
    }
    /// Ready, and nothing is left to wait for before it lands.
    fn cleared(&self) -> bool {
        self.ready() && !self.unsure
    }
    fn out(&self) -> Option<&str> {
        match &self.standing {
            Standing::Out(why, _) => Some(why),
            _ => None,
        }
    }
}
type SourceMap = BTreeMap<u64, Source>;

/// The last flight that can land with all ahead of it: it passed, nothing ahead of it failed, and
/// every pull request in them is `ready`. For one ahead that has not passed itself, its test has to
/// do: `covers(k, i)` says whether the test of `k` had all that the one of `i` needs.
fn landable(
    verdicts: &[&Verdict],
    ready: impl Fn(usize) -> bool,
    covers: impl Fn(usize, usize) -> bool,
) -> Option<usize> {
    let mut found = None;
    for (k, verdict) in verdicts.iter().enumerate() {
        if **verdict == Verdict::Red || !ready(k) {
            break;
        }
        let passed = |i: usize| *verdicts[i] == Verdict::Green || covers(k, i);
        if **verdict == Verdict::Green && (0..k).all(passed) {
            found = Some(k);
        }
    }
    found
}

/// Which pull requests fly next.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Boarding {
    /// This group of the suspects.
    Suspect(usize),
    /// Those that are ready.
    Fresh,
    /// Those whose own check still runs.
    Early,
}
/// `behind`: whether the last flight in the air is a suspect one, if any flies. `suspect`: the first
/// group that may fly.
fn boarding(
    behind: Option<bool>,
    suspect: Option<usize>,
    fresh_next: bool,
    ready: bool,
    early: bool,
) -> Option<Boarding> {
    let suspect = suspect.map(Boarding::Suspect);
    // A flight of suspects is likely to fail, and would take down whatever flies behind it.
    if behind == Some(true) {
        return suspect;
    }
    let fresh = ready.then_some(Boarding::Fresh);
    let both = if fresh_next {
        fresh.or(suspect)
    } else {
        suspect.or(fresh)
    };
    both.or(early.then_some(Boarding::Early))
}
/// How likely one of the flights in the air is to go red; half the groups from a failed one are.
fn chance(flights: &[Flight], red: &Value) -> Result<f64> {
    let (r, t) = split::counts(Some(red))?;
    let share = (r + 0.1) / (t + 5.);
    let safe = |f: &Flight| {
        if f.suspect {
            0.5
        } else {
            (1. - share).powi(f.group.members.len() as i32)
        }
    };
    Ok(1. - flights.iter().map(safe).product::<f64>())
}

/// What to write on a pull request.
enum News {
    /// It goes back to its author.
    Returned,
    /// Why lit holds it up; empty if that is over.
    Held(String),
    /// Why lit has nothing to do with it any more.
    Left(String),
}
/// What a step came to.
enum Next {
    /// Something changed: look again.
    Again,
    /// Something changed, and someone has to hear of this.
    Trouble(String),
    /// Nothing is left to do now, but in a moment there can be, and no event will say so.
    Soon,
    /// Only GitHub's word on these is missing. It can take a moment, and no event says so.
    Unsure(Vec<Member>),
    /// Nothing is left to do now. With a reason, someone has to do something first.
    Rest(Option<String>),
}
/// How far GitHub's own merges of a batch got.
struct Merged {
    /// So many of its pull requests are on the branch, which is at this commit then.
    count: usize,
    at: String,
    /// Why it stopped, and at which pull request if that one is the reason.
    stopped: Option<(String, Option<usize>)>,
}

#[allow(clippy::too_many_arguments)]
impl Intake<'_> {
    /// One pass of lit's own queue: step until nothing is left to do.
    pub(super) fn own_tick(&mut self, label: &str, own: &Own) -> Result<()> {
        self.active = format!("refs/heads/lit/train/{}", self.src.branch);
        self.here = self.here(own);
        let rules = self.rules(own)?;
        let (mut failures, mut looks, mut trouble) = (0, 0, None);
        for _ in 0..100 {
            let next = self.step(label, own, &rules);
            if !matches!(next, Ok(Next::Unsure(_))) {
                looks = 0;
            }
            match next {
                Ok(Next::Again) => {}
                Ok(Next::Trouble(why)) => trouble = Some(why),
                Ok(Next::Unsure(some)) => match SETTLING.get(looks) {
                    Some(wait) => {
                        if looks == 0 {
                            println!("Waiting for GitHub's word on {}.", list(&some));
                        }
                        pause(*wait);
                        looks += 1;
                    }
                    // The others go on without them.
                    None => {
                        let some = some.iter().map(|(n, _)| *n);
                        self.src.unsettled.borrow_mut().extend(some);
                    }
                },
                Ok(Next::Soon) => {
                    let before = now()?;
                    pause(20);
                    if now()? == before {
                        return Ok(()); // a clock that stands still never gets there
                    }
                }
                Ok(Next::Rest(why)) => match why.or(trouble) {
                    None => return Ok(()),
                    Some(why) => return Err(hold(why)),
                },
                Err(Error::Operation(e)) if failures < 3 => {
                    println!("Looking again after a failed operation: {e}");
                    pause(1 << failures);
                    failures += 1;
                }
                Err(e) => return Err(e),
            }
        }
        Err(hold(
            "The queue kept changing under this pass. The next one goes on.",
        ))
    }

    /// Where lit itself runs. Its job can be one of those in the run that tests a batch: then ask
    /// GitHub what that job is called, which can be another name than its id.
    fn here(&self, own: &Own) -> guard::Here {
        let var = |k: &str| std::env::var(k).unwrap_or_default();
        let mut here = guard::Here {
            run: var("GITHUB_RUN_ID").parse().ok(),
            workflow: var("GITHUB_WORKFLOW"),
            ..guard::Here::default()
        };
        let front = format!("{}/", self.src.repository);
        let end = format!("@{}", self.target);
        let path = var("GITHUB_WORKFLOW_REF");
        let path = path.strip_prefix(&front).and_then(|p| p.strip_suffix(&end));
        here.file = path.unwrap_or("").to_owned();
        if let (Some(run), true) = (here.run, own.dispatch.is_some()) {
            let repo = self.src.repository;
            let path = format!("repos/{repo}/actions/runs/{run}/jobs?per_page=100");
            let found = self.src.client.get(&path).unwrap_or(Value::Null);
            let runner = var("RUNNER_NAME");
            let rows = found.get("jobs").and_then(|j| j.array().ok());
            let rows = rows.unwrap_or_default();
            let me = rows.iter().find(|j| {
                string(j, "status") == Some("in_progress")
                    && string(j, "runner_name") == Some(&runner)
            });
            here.job = me.map_or(String::new(), |j| text(j, "name"));
            let failed = rows
                .iter()
                .filter(|j| matches!(string(j, "conclusion"), Some("failure" | "timed_out")));
            here.failed = failed.map(|j| text(j, "name")).collect();
            here.results = var("LIT_NEEDS");
        }
        here
    }
    /// The checks the branch requires of everything that lands, whichever way it lands.
    fn rules(&self, own: &Own) -> Result<Rules> {
        let (repo, branch) = (self.src.repository, self.src.branch);
        let name = crate::propose::encode(branch);
        let read = |path: String| match self.src.client.get(&path) {
            // A private repository on a free plan cannot have rules.
            Err(e) if e.contains("Upgrade to GitHub") => Ok(Value::Null),
            Err(e) => Err(hold(format!("Could not read the rules of {branch}: {e}"))),
            Ok(found) => Ok(found),
        };
        let rules = read(format!("repos/{repo}/rules/branches/{name}?per_page=100"))?;
        let about = read(format!("repos/{repo}/branches/{name}"))?;
        let mut required = Vec::new();
        let mut strict = false;
        let mut kinds = BTreeSet::new();
        for rule in rules.array().unwrap_or_default() {
            let kind = string(rule, "type").unwrap_or("");
            kinds.insert(kind);
            if let ("required_status_checks", Some(p)) = (kind, rule.get("parameters")) {
                strict |= flag(p, "strict_required_status_checks_policy");
                for c in p.field("required_status_checks")?.array()? {
                    let app = c.get("integration_id").and_then(|a| a.number().ok());
                    required.push((c.field("context")?.string()?.to_owned(), app));
                }
            }
        }
        let classic = about
            .get("protection")
            .and_then(|p| p.get("required_status_checks"))
            .and_then(|r| r.get("checks"))
            .and_then(|c| c.array().ok())
            .unwrap_or_default();
        for c in classic {
            let app = c.get("app_id").and_then(|a| a.number().ok());
            required.push((c.field("context")?.string()?.to_owned(), app));
        }
        required.sort();
        required.dedup();
        let protected = flag(&about, "protected");
        // Where the token may not ask for the queue, GitHub's own refusal says it.
        let queue = || self.src.client.merge_queue(repo, branch) == Some(true);
        if kinds.contains("merge_queue") || (protected && queue()) {
            if own.land != Land::Push {
                return Err(hold(format!("{branch} asks for a merge queue, so GitHub merges nothing outside its own. Turn that off to use `--queue lit`, or leave out `--queue lit`.")));
            }
            if self.src.checks.len() < 2 {
                return Err(hold(format!("{branch} asks for a merge queue: a pull request's own check may not be the whole test there. Name the check of the full test with --direct-context.")));
            }
        }
        if strict && own.land != Land::Push {
            return Err(hold(format!("{branch} asks for branches to be up to date before merging, so GitHub would refuse all but one pull request of a batch. Turn that off: lit tests the exact result instead.")));
        }
        if kinds.contains("required_linear_history") && own.land != Land::Squash {
            let why = match own.land {
                Land::Push => "and a batch that lit pushes has merge commits",
                _ => "so GitHub makes no merge commits there",
            };
            return Err(hold(format!(
                "{branch} asks for a linear history, {why}. Use --land squash."
            )));
        }
        let classic = about.get("protection").is_some_and(|p| flag(p, "enabled"));
        // Where only some may update the branch, GitHub calls every pull request blocked.
        let hides = |kind: &&&str| !READ.contains(*kind) && !OPEN.contains(*kind);
        let veto = match kinds.iter().find(hides) {
            Some(kind) => Some((format!("the rule `{kind}` holds"), "that rule")),
            None => classic.then(|| {
                let what = "its classic branch protection holds";
                (what.to_owned(), "keep all its rules in rulesets")
            }),
        };
        if let Some((what, or)) = veto.filter(|_| kinds.contains("update")) {
            return Err(hold(format!("Only some may update {branch}, so GitHub calls every pull request there blocked, and lit cannot tell which ones {what} back. Remove \"Restrict updates\" or {or}.")));
        }
        let boards = &self.src.checks[0];
        let lands = self.src.checks.get(1).unwrap_or(boards);
        let others = lands.names.iter().filter(|(kind, _)| kind.foreign());
        let others = others.map(|(_, name)| name.clone());
        let others = others.filter(|name| !own.lifts(name)).collect();
        let boards = boards.clone().and_required(&required);
        required.retain(|(name, _)| !own.lifts(name));
        let full = |flows| {
            let check = self.src.checks.get(1);
            check.map_or(vec![], |c| c.named(flows))
        };
        Ok(Rules {
            boards,
            lands: lands.clone().and_required(&required),
            full: full(false),
            flows: full(true),
            others,
            closed: kinds.contains("update"),
            none: kinds.is_empty() && !protected,
            hidden: classic || kinds.iter().any(|kind| !READ.contains(kind)),
        })
    }

    fn step(&mut self, label: &str, own: &Own, rules: &Rules) -> Result<Next> {
        let now = now()?;
        let branch = self.src.branch;
        let refs = self.own_refs()?;
        let main = refs
            .get(&self.target)
            .cloned()
            .ok_or("Missing intake target branch")?;
        if self.close_other_queue(&refs)? {
            return Ok(Next::Again);
        }
        let mut lock = refs.get(&self.active).cloned().unwrap_or_default();
        self.fetch(
            [main.as_str(), lock.as_str()]
                .into_iter()
                .filter(|o| !o.is_empty()),
        )?;
        let mut train = self.load(&lock, own, &now)?;
        if !self.here.job.is_empty() {
            train.home = Some((self.here.workflow.clone(), self.here.job.clone()));
        } else if let Some(home) = train.home.clone() {
            (self.here.workflow, self.here.job) = home;
        }
        if self.locate(own, &main, &mut train, &now)? {
            self.save(&lock, &main, &train, vec![])?;
            return Ok(Next::Again);
        }
        // One without a test of its own is in the record only while GitHub merges it (see `solo`).
        train.flights.retain(|f| f.asks > 0);

        // The checks of the flights come first and the pull requests last: whether these still are
        // as they boarded is what lit must know best when it lands them.
        let tips: Vec<_> = train
            .flights
            .iter()
            .chain(&train.control)
            .map(|f| f.tip.as_str())
            .collect();
        let foreign = { rules.lands.names.iter() }.any(|(kind, _)| kind.foreign());
        let reports = self.src.reports(&tips, own.dispatch.is_some(), foreign)?;
        let mut labelled = self.labelled(label)?;
        let mut numbers = train.known();
        numbers.extend(&labelled);
        // The comment on one that is gone has to say so.
        numbers.extend(train.notes.keys());
        let numbers: Vec<_> = numbers.into_iter().collect();
        let found = self.src.pull_now(&numbers, EXTRA)?;
        // Those for another branch are another pass's business.
        labelled.retain(|n| {
            let pr = &found[n].0;
            *pr != Value::Null && string(pr, "baseRefName").is_none_or(|b| b == branch)
        });
        let how = "lit tests it together with other ready pull requests and lands it.";
        if self.take_over(&labelled, &found, label, how)? {
            return Ok(Next::Again);
        }
        let mut before = train.clone();
        self.release(&mut train, &found, label, own, rules, &main, &now);
        let flows = self.flows(&main)?;
        if let Some(why) = self.queue_alone(own, rules, &flows) {
            return Ok(Next::Rest(Some(why)));
        }
        let mut own_reports = BTreeMap::new();
        for n in numbers.iter().filter(|n| found[n].0 != Value::Null) {
            own_reports.insert(*n, self.own_reports(own, &found[n].0)?);
        }
        let of_all = |pick| self.src.times(own_reports.values(), pick);
        let times = Took {
            most: of_all(u64::max),
            least: of_all(u64::min),
        };
        let mut sources = SourceMap::new();
        for (n, reports) in own_reports {
            let n = &n;
            let pr = &found[n].0;
            let mut source = self.source(
                *n, pr, reports, label, own, rules, &flows, &mut train, &times, &now,
            )?;
            // Its own newest run can be without the job that its batch went without.
            let over = |h: &&Held| !h.job.is_empty() && self.src.outdated(&h.job, &source.reports);
            if let Some(held) = train.held.get(n).filter(over) {
                println!("Took #{n} back: its newest run has no `{}`.", held.job);
                train.held.remove(n);
                let reports = source.reports;
                source = self.source(
                    *n, pr, reports, label, own, rules, &flows, &mut train, &times, &now,
                )?;
            }
            sources.insert(*n, source);
        }
        // A comment that lit was done with one is out of date once that is in line again.
        for n in &labelled {
            if let Some(id) = train.ended.remove(n) {
                train.notes.insert(*n, (id, DONE.into()));
            }
        }
        // Someone wants one tried that waits for the branch to pass: it may be what repairs that.
        let mut wanted = Vec::new();
        for g in train.suspects.iter_mut().filter(|g| g.accused == BROKEN) {
            let again = |(n, _): &Member| labelled_since(&found[n].0, "LabeledEvent", label, &g.at);
            wanted.extend(g.members.iter().filter(|m| again(m)).cloned());
            g.members.retain(|m| !again(m));
        }
        if !wanted.is_empty() {
            println!(
                "Trying {} by itself: its label was put on again.",
                list(&wanted)
            );
        }
        let wanted = wanted.into_iter().map(|m| Group::of(vec![m]));
        train.suspects.splice(0..0, wanted.collect::<Vec<_>>());
        train.quiet.retain(|n, _| sources.contains_key(n));
        train.left.retain(|n, _| sources.contains_key(n));
        let gone = |(n, h): &Member| match sources.get(n) {
            Some(s) if s.head == *h => s.out().map(str::to_owned),
            Some(_) => Some("it was pushed to again".to_owned()),
            None => Some("GitHub does not show it any more".to_owned()),
        };
        for g in &mut train.suspects {
            g.members.retain(|m| gone(m).is_none());
        }
        train.suspects.retain(|g| !g.members.is_empty());
        let left = train.flights.iter().enumerate().find_map(|(k, f)| {
            let member = f.group.members.iter().find(|m| gone(m).is_some())?;
            Some((k, member.0, gone(member)?))
        });
        if let Some((k, n, why)) = left {
            println!("#{n} leaves batch {}: {why}.", short(&train.flights[k].tip));
            let times = train.left.entry(n).or_default();
            *times = match self.src.unsettled.borrow().contains(&n) {
                true => LEAVES,
                false => *times + 1,
            };
            let down = train.ground(k, own, branch, &now);
            train.requeue(down);
            self.save(&lock, &main, &train, vec![])?;
            return Ok(Next::Again);
        }

        let mut seen = Vec::new();
        for f in train.flights.iter().chain(&train.control) {
            let reports = &reports[&f.tip];
            seen.push(self.look(own, rules, &train, f, reports, &sources, &times.most, &now)?);
        }
        for (f, s) in train.flights.iter().chain(&train.control).zip(&seen) {
            if matches!(s.verdict, Verdict::Green | Verdict::Red | Verdict::Short(_))
                && (train.over.is_empty() || since(&train.over, &f.asked) > 0)
            {
                train.over = f.asked.clone();
            }
            // Good to know before the first landing.
            if s.verdict == Verdict::Green && train.took == 0 {
                train.took = took(f, s, &now);
            }
        }
        let (seen, checked) = seen.split_at(train.flights.len());
        let verdicts: Vec<_> = seen.iter().map(|s| &s.verdict).collect();
        // Before anything lands, which moves the branch.
        if let (Some(control), Some(seen)) = (train.control.clone(), checked.first()) {
            if self.sound(own, &mut train, &control, seen, &main, &now)? {
                self.save(&lock, &main, &train, vec![])?;
                return Ok(Next::Again);
            }
        }
        let aboard = |i: usize| train.flights[i].group.members.iter();
        let covers = |k: usize, i: usize| {
            let (group, tip) = (&train.flights[i].group, &train.flights[k].tip);
            let lacks = self.lacking(own, rules, group, &sources, &seen[k].jobs, tip);
            lacks.is_none()
        };
        let clear = |i: usize| aboard(i).all(|(n, _)| sources[n].cleared());
        let fit = |i: usize| aboard(i).all(|(n, _)| sources[n].ready() || sources[n].settling());
        if let Some(k) = landable(&verdicts, clear, covers) {
            train.took = took(&train.flights[k], &seen[k], &now).max(train.took * 4 / 5);
            let mut passed = Names::new();
            for s in seen[..=k].iter().filter(|s| s.verdict == Verdict::Green) {
                train.learn(&s.jobs);
                passed.append(&mut s.names(|d| d.ran && !d.failed));
            }
            return self.land_first(own, &lock, &main, train, k + 1, &passed, &sources, &now);
        }
        if let Some(k) = landable(&verdicts, fit, covers) {
            let unsure = (0..=k)
                .flat_map(aboard)
                .filter(|(n, _)| sources[n].settling());
            return Ok(Next::Unsure(unsure.cloned().collect()));
        }
        // One that has boarded early and waits for what can take any time holds up the others aboard and
        // behind it: no longer than a new test of theirs takes, and less if it takes unusually long or if
        // those behind it have to be tested again anyway. What hangs for one alone most likely does so in
        // the test of the batch too.
        let late = |i: usize| {
            let at = string(&seen[i].row, "createdAt").unwrap_or(&now);
            let green = *verdicts[i] == Verdict::Green;
            let failed = i == 0 && verdicts.get(1).is_some_and(|v| **v == Verdict::Red);
            let long = failed || since(at, &now) >= train.took.max(SILENT as u64) as i64;
            let long = long && green;
            let its = |m: &Member| {
                let (name, lag) = sources[&m.0].lags.as_ref()?;
                let goes = long || *lag == Lag::Late || *lag == Lag::Hangs && !green;
                goes.then(|| (m.clone(), clean(name), *lag))
            };
            aboard(i).filter_map(its).collect::<Vec<_>>()
        };
        let first = (0..verdicts.len()).find(|i| match verdicts[*i] {
            Verdict::Green => !late(*i).is_empty(),
            Verdict::Unseen | Verdict::Running => late(*i).iter().any(|w| w.2 == Lag::Hangs),
            _ => false,
        });
        let known = train.known();
        let in_line = |n: &u64| !known.contains(n) && sources[n].ready();
        let others = |k: &usize| {
            let mut rest = *k..verdicts.len();
            labelled.iter().any(in_line) || rest.any(|i| late(i).len() < aboard(i).count())
        };
        if let Some(k) = first.filter(others) {
            let who: Vec<_> = (k..verdicts.len()).flat_map(late).collect();
            for ((n, _), name, lag) in &who {
                let why = match lag {
                    Lag::Hangs => format!("`{name}` takes far longer on it than usual"),
                    _ => format!("only `{name}` is missing on it"),
                };
                println!("#{n} makes room for the others: {why}. It boards again once that is in.");
                train.left.insert(*n, LEAVES);
            }
            let down = train.ground(k, own, branch, &now);
            train.requeue(down);
            for g in &mut train.suspects {
                g.members.retain(|m| who.iter().all(|w| w.0 != *m));
            }
            train.suspects.retain(|g| !g.members.is_empty());
            self.save(&lock, &main, &train, vec![])?;
            return Ok(Next::Again);
        }
        if let Some(first) = seen.first() {
            let settled = aboard(0).all(|(n, _)| !sources[n].tells);
            // One behind it holds the same pull requests and more: if that passes, all is well. But
            // one that got no answer for so long never ends, and neither will those behind it.
            let hope = !first.spent
                && seen[1..].iter().any(|s| {
                    matches!(
                        s.verdict,
                        Verdict::Unseen | Verdict::Running | Verdict::Green
                    )
                });
            let over = match &first.verdict {
                // A pull request whose own check fails is out, and then it is nobody else's fault.
                Verdict::Red if settled => {
                    self.failed(own, &mut train, first, &now)?;
                    Some(Next::Again)
                }
                Verdict::Void(why) if !hope => {
                    self.unanswered(own, &mut train, why, first, &now);
                    Some(Next::Again)
                }
                Verdict::Short(job) => {
                    let why = self.untested(own, rules, &mut train, job, &sources, &main, &now);
                    Some(Next::Trouble(why))
                }
                _ => None,
            };
            if let Some(next) = over {
                self.save(&lock, &main, &train, vec![])?;
                return Ok(next);
            }
        }

        if train.flights.is_empty() {
            if let Some(solo) = self.solo(own, rules, &train, &labelled, &sources, &main, &now)? {
                if sources[&solo.group.members[0].0].unsure {
                    return Ok(Next::Unsure(solo.group.members));
                }
                train.flights.push(solo.clone());
                if own.land != Land::Push {
                    // If this pass dies while GitHub merges, the next one has to know of it.
                    lock = match self.save(&lock, &main, &train, vec![]) {
                        Err(Error::Operation(e)) if e.contains(WITHHELD) => {
                            return self.unpushable(own, &lock, &main, train, e, &now);
                        }
                        saved => saved?,
                    };
                }
                let ran = sources[&solo.group.members[0].0].ran.iter();
                let passed = ran.map(|(file, name)| judge::key(file, name)).collect();
                return self.land_first(own, &lock, &main, train, 1, &passed, &sources, &now);
            }
        }
        let halted = verdicts
            .iter()
            .any(|v| matches!(v, Verdict::Red | Verdict::Void(_) | Verdict::Short(_)));
        if !halted {
            let held = train.held.len();
            if let Some(tip) = self.cut(own, &main, &mut train, &labelled, &sources, &now)? {
                return self.launch(own, &lock, &main, train, &tip, &now);
            }
            if train.held.len() > held {
                self.save(&lock, &main, &train, vec![])?;
                return Ok(Next::Again);
            }
        }

        // Nothing else moves, and no event says when GitHub has made up its mind.
        let doubtful = |n: &&u64| matches!(sources[n].standing, Standing::Doubtful(_));
        let doubts: Vec<_> = labelled.iter().filter(doubtful).collect();
        if !doubts.is_empty() {
            let doubts = doubts.into_iter().map(|n| (*n, sources[n].head.clone()));
            return Ok(Next::Unsure(doubts.collect()));
        }
        // Nothing moves now. Ask again for tests that never started, and tell people what is up.
        let mut stuck = None;
        let mut asks = Vec::new();
        let patience = train.patience();
        let all = seen.iter().chain(checked);
        for (f, s) in train.flights.iter_mut().chain(&mut train.control).zip(all) {
            let waited = since(&f.asked, &now);
            if s.verdict == Verdict::Unseen {
                let silent = since(&f.started, &now);
                if silent >= SILENT {
                    stuck = Some(self.silence(own, f, silent));
                }
                if waited >= if f.asks < 3 { SHOWS } else { RETRY } {
                    f.asked = now.clone();
                    f.asks += 1;
                    asks.push(f.clone());
                }
            } else if s.verdict == Verdict::Running && s.queued {
                let (batch, minutes, run) = (short(&f.tip), waited / 60, s.page.as_str());
                if !s.jobless {
                    if waited >= patience {
                        stuck = Some(format!("The test of batch {batch} has waited {minutes} minutes for a runner, for another run in its concurrency group or for someone's approval: {run}"));
                    }
                    continue;
                }
                // A run has its jobs within seconds, also where no runner is free. Now and then GitHub
                // loses one, which never gets any.
                if waited < if f.asks < 3 { SILENT } else { RETRY } {
                    continue;
                }
                let why = format!(
                    "GitHub has given the run that tests batch {batch} no job for {minutes} minutes"
                );
                let again =
                    format!("{why}, so lit cancels it and has that batch tested again: {run}");
                match self.cancel(run) {
                    true if f.asks < 3 => println!("{again}"),
                    true => stuck = Some(again),
                    false => {
                        stuck = Some(format!(
                            "{why}. Cancel it, and lit has that batch tested again: {run}"
                        ))
                    }
                }
                f.asked = now.clone();
                f.asks += 1;
                asks.push(f.clone());
            }
        }
        if train.moves >= MOVES {
            stuck = Some(self.crowded(&main, &train));
        }
        self.sweep(&refs, own, &mut train, &now);
        let news = self.news(&train, label, &labelled, &found, &sources);
        if !self.saved.get() && !(news.is_empty() && train.owed.is_empty()) {
            // What lit cannot write down it would tell people again on every pass.
            lock = self.save(&lock, &main, &train, vec![])?;
            before = train.clone();
        }
        self.start_owed(&mut train, &mut stuck);
        self.tell(&mut train, news, label);
        if let Some(broken) = train.broken.as_ref().filter(|b| b.reds >= REDS) {
            let waiting = train.grounded();
            let who = match waiting.len() {
                0 => "Nobody goes back".to_owned(),
                1 => format!("{} waits", list(&waiting)),
                _ => format!("{} wait", list(&waiting)),
            };
            let next = match broken.stands() / 3600 {
                1 => "an hour".to_owned(),
                hours => format!("{hours} hours"),
            };
            stuck = Some(format!("{branch} by itself does not pass its test at {}, so what fails on top of it proves nothing. {who} until {branch} moves, or passes when lit tests it again, {next} after the last time. To have one of them tried by itself at once, because it repairs {branch} or what was wrong is over, take its `{label}` label off and put it on again.", short(&broken.commit)));
        }
        if train != before {
            self.save(&lock, &main, &train, vec![])?;
        }
        for f in &asks {
            self.revive(own, f)?;
            self.ask(own, f)?;
        }
        if lock.is_empty() && labelled.is_empty() {
            self.offer(label);
        }
        self.board_lines(own, &train, seen, &labelled, &sources, &now);
        // The end of a check or a flight wakes lit, but nothing does for a check that never starts.
        let absent = |q: &Quiet| !q.since.is_empty() && since(&q.since, &now) < ABSENT;
        let idle = stuck.is_none() && train.flights.is_empty() && own.dispatch.is_some();
        if idle && rules.boards.flows() && train.quiet.values().any(absent) {
            return Ok(Next::Soon);
        }
        let unheard = || self.unheard(rules, &flows, &labelled, &sources);
        Ok(Next::Rest(stuck.or_else(unheard)))
    }
    /// Why nothing can land where only GitHub's merge queue runs a job that has to pass: GitHub takes
    /// one that is skipped for one that passed, so every batch would land without it.
    fn queue_alone(&self, own: &Own, rules: &Rules, flows: &Flows) -> Option<String> {
        let branch = self.src.branch;
        // The full test of `--direct-context` is missed by itself where it did not run.
        let names = rules.lands.names.iter().filter(|(kind, _)| kind.a_job());
        let mut names = names.filter(|(_, name)| !rules.full.contains(name));
        names.find_map(|(_, name)| {
            let can = |w: &Workflow, event| {
                let jobs = w.named(name, event);
                jobs.iter().any(|job| job.runs != Some(false))
            };
            let pulls = |w: &Workflow| w.runs_for_pulls(branch) && can(w, Event::Pull(branch));
            let only = { flows.values().flat_map(|w| w.queue_only(branch)) }
                .find(|only| goes_by(&only.check, name))?;
            if flows.values().any(|w| can(w, Event::Batch) || pulls(w)) {
                return None;
            }
            let event = match own.dispatch {
                Some(_) => "workflow_dispatch",
                None => "pull_request",
            };
            Some(format!("A batch has to pass `{0}`, and by an `if:` in {1} that job only runs for GitHub's merge queue, so every batch would land without it. Let it run for `{event}` too.", clean(name), only.file))
        })
    }
    /// What lit's own workflow has to be told of the others, where a pull request waits for one of them
    /// and nothing starts lit when that is over.
    fn unheard(
        &self,
        rules: &Rules,
        flows: &Flows,
        labelled: &[u64],
        sources: &SourceMap,
    ) -> Option<String> {
        let (branch, path) = (self.src.branch, self.here.file.as_str());
        let home = flows.get(path.strip_prefix(WORKFLOWS)?.strip_prefix('/')?)?;
        let deaf = |name: &str| home.hears(name) == Some(false);
        labelled.iter().find_map(|n| {
            let source = sources.get(n).filter(|s| s.out().is_none())?;
            let missing = self.src.missing(&rules.boards, &source.reports);
            let lost = { missing.into_iter() }.find(|(kind, name)| {
                *kind == guard::Kind::Workflow && !flows.values().any(|w| w.name == *name)
            });
            if let Some((_, name)) = lost {
                let name = clean(name);
                return Some(format!("No workflow on {branch} is called `{name}`, so nothing starts lit when the checks of #{n} are over, and it can take an hour longer than it has to. If that workflow has another name now, change it in {path}: in `context`, and in `workflows` under `workflow_run`."));
            }
            let awaited = self.src.awaited(&rules.boards, &source.reports, flows);
            if source.standing != Standing::Waiting || !awaited.iter().all(|name| deaf(name)) {
                return None;
            }
            let names: Vec<_> = awaited.iter().map(|w| format!("`{}`", clean(w))).collect();
            let (names, verb) = (names.join(" and "), if names.len() > 1 { "are" } else { "is" });
            (!awaited.is_empty()).then(|| format!("#{n} waits for {names}, and nothing starts lit when that {verb} over, so it can take an hour longer than it has to. Add {names} to `workflows` under `workflow_run` in {path}."))
        })
    }
    /// Nothing gets through while others push to the branch faster than a test takes.
    fn crowded(&self, main: &str, train: &Train) -> String {
        let branch = self.src.branch;
        let who = self.repo.text(&["log", "-1", "--format=%an", main], None);
        let who = who.map_or(String::new(), |who| format!(", last by {}", clean(&who)));
        let test = match train.took / 60 {
            0 => String::new(),
            minutes => format!(", which takes about {minutes} minutes"),
        };
        format!("{branch} was pushed to {} times in a row before the test of a batch was over{test}{who}. Every push starts it anew. Let lit land those changes as well, or have fewer pushes go past it.", train.moves)
    }
    /// Creates the label where nobody has done it yet, so that there is something to put on.
    fn offer(&self, label: &str) {
        let path = format!("repos/{}/labels", self.src.repository);
        let one = format!("{path}/{}", crate::propose::encode(label));
        let known = self.src.client.get(&one);
        if !known.is_err_and(|e| e.starts_with("GitHub 404")) {
            return;
        }
        let made = object([
            ("name", label.into()),
            ("color", "0e8a16".into()),
            (
                "description",
                "lit tests and lands this pull request".into(),
            ),
        ]);
        match self.src.client.post(&path, made) {
            Ok(_) => println!("Created the label `{label}`."),
            Err(e) => println!("Create the label `{label}` yourself; lit could not: {e}"),
        }
    }

    fn own_refs(&self) -> Result<Refs> {
        let branch = self.src.branch;
        let found = self.repo.text(
            &[
                "ls-remote",
                "--heads",
                &self.url,
                &self.target,
                &self.active,
                &format!("refs/heads/lit/active/{branch}"),
                &format!("refs/heads/lit/parallel/{branch}"),
                &format!("refs/heads/lit/flight/{branch}/*"),
                "refs/heads/lit/ready/*",
            ],
            None,
        )?;
        found
            .lines()
            .map(|l| {
                let (oid, name) = l.split_once('\t').ok_or("Invalid Git reference")?;
                if !guard::oid(oid) {
                    return Err("Invalid Git reference".into());
                }
                Ok((name.to_owned(), oid.to_owned()))
            })
            .collect()
    }
    /// The record, checked against the commits it names. One that lit cannot use is as good as
    /// none: it holds nothing that the labels and the branch do not say again.
    fn load(&self, lock: &str, own: &Own, now: &str) -> Result<Train> {
        if lock.is_empty() {
            return Ok(Train::default());
        }
        let said = self.repo.text(&["show", "-s", "--format=%B", lock], None)?;
        let read = json::parse(&said).map_err(Error::from);
        let mut train = match read.and_then(|v| Train::read(&v)) {
            Ok(train) => train,
            Err(e) => {
                println!(
                    "Starting over: cannot read the record {} ({e}).",
                    short(lock)
                );
                return Ok(Train::default());
            }
        };
        if let Err(e) = self.vouched(&train) {
            println!(
                "Starting over: the record {} is of no use ({e}).",
                short(lock)
            );
            let mut fresh = Train::default();
            for f in train.flights.iter().chain(&train.control) {
                fresh.drop_branch(f, own, self.src.branch, now);
            }
            return Ok(fresh);
        }
        // Whoever may write to the record may not be allowed all that lit's token is: it cannot
        // name other branches to delete or other workflows to start.
        train.sweep.retain(|b, _| for_a_batch(b, self.src.branch));
        train.owed.retain(|w| own.after.contains(w));
        Ok(train)
    }
    /// Who is aboard a flight is what its commits say, and each flight stands on the one ahead.
    fn vouched(&self, train: &Train) -> Result<()> {
        let mut last: Option<&str> = None;
        for f in &train.flights {
            if last.is_some_and(|tip| tip != f.base) {
                return Err(hold("a flight does not stand on the one ahead of it"));
            }
            let name = batch_name(&f.base, &f.tip);
            let known = self.flown.borrow().get(&name).cloned();
            let aboard = match known {
                Some(aboard) => aboard,
                None => manifest(&self.repo, &name, &f.tip, &f.base)?,
            };
            if aboard != f.group.members {
                return Err(hold("a flight's list disagrees with its commits"));
            }
            self.flown.borrow_mut().insert(name, aboard);
            last = Some(&f.tip);
        }
        Ok(())
    }
    /// Stores the train together with `edits`, in one push. The new record.
    fn save(&self, lock: &str, main: &str, train: &Train, mut edits: Vec<Edit>) -> Result<String> {
        let record = self.stored(lock, main, train)?;
        let made = record.2.clone();
        edits.push(record);
        self.push(edits).map_err(|e| match e {
            Error::Operation(e) if e.contains("GH013") || e.contains("protected branch") => {
                Error::Hold(format!("{e}\nA rule of this repository refuses the branches lit keeps its records in. Exclude `refs/heads/lit/**/*` from it."))
            }
            Error::Operation(e) if self.in_the_way() => no_room(&e),
            e => e,
        })?;
        self.saved.set(true);
        Ok(made)
    }
    /// Whether there is a branch that leaves no room for lit's own.
    fn in_the_way(&self) -> bool {
        let args = ["ls-remote", self.url.as_str(), "refs/heads/lit"];
        let found = self.repo.text(&args, None);
        found.is_ok_and(|found| !found.is_empty())
    }
    fn stored(&self, lock: &str, main: &str, train: &Train) -> Result<Edit> {
        // Its parent keeps the commits of every flight within reach.
        let parent = train.flights.last().map_or(main, |f| &f.tip);
        let next = self.record(&train.write(), parent)?;
        Ok((self.active.clone(), lock.into(), next))
    }
    fn tree(&self, commit: &str) -> Result<String> {
        Ok(self
            .repo
            .text(&["rev-parse", &format!("{commit}^{{tree}}")], None)?)
    }

    /// Brings the train in line with where the branch is. True when that changed it.
    fn locate(&self, own: &Own, main: &str, train: &mut Train, now: &str) -> Result<bool> {
        let branch = self.src.branch;
        let mut changed = false;
        let control = train.control.as_ref().map(|c| &c.base);
        let broken = train.broken.as_ref().map(|b| &b.commit);
        if control.into_iter().chain(broken).any(|at| at != main) {
            let before = train.clone();
            // Whether that repaired it is worth knowing before the next batch fails.
            train.doubt |= train.broken.is_some();
            train.forgive();
            // Whether tests get an answer at all is as good to know from the commit before.
            if !train.suspects.iter().any(Group::silent) {
                if let Some(c) = train.control.take() {
                    train.drop_branch(&c, own, branch, now);
                }
            }
            changed = *train != before;
        }
        let Some(first) = train.flights.first() else {
            return Ok(changed);
        };
        // GitHub's merges make commits of their own; the tree is what was tested.
        let content = match own.land {
            Land::Push => String::new(),
            _ => self.tree(main)?,
        };
        let here = |oid: &str| -> Result<bool> {
            Ok(match own.land {
                Land::Push => oid == main,
                _ => self.tree(oid)? == content,
            })
        };
        if here(&first.base)? {
            return Ok(changed);
        }
        for k in (0..train.flights.len()).rev() {
            if here(&train.flights[k].tip)? {
                // Did lit land it, or did someone else, before its test was over?
                println!(
                    "{branch} holds batch {} already.",
                    short(&train.flights[k].tip)
                );
                self.arrived(own, train, k + 1, main, None, now)?;
                return Ok(true);
            }
        }
        if own.land != Land::Push {
            let mut aboard = Vec::new();
            for (n, head, tree) in self.steps(&train.flights)? {
                aboard.push((n, head));
                if tree == content {
                    println!(
                        "The pass that was landing {} got as far as #{n}.",
                        list(&aboard)
                    );
                    self.partly(own, train, aboard, now);
                    return Ok(true);
                }
            }
        }
        let who = self
            .repo
            .text(&["log", "-1", "--format=%an: %s", main], None)
            .unwrap_or_default();
        println!(
            "{branch} moved to {} ({who}). The batches in the air were built on the commit before, so they are built again.",
            short(main)
        );
        train.forgive();
        train.moves += 1;
        let down = train.ground(0, own, branch, now);
        train.requeue(down);
        Ok(true)
    }
    /// The pull requests of `flights` in the order they land, each with the tree the branch has then.
    fn steps(&self, flights: &[Flight]) -> Result<Vec<(u64, String, String)>> {
        let mut steps = Vec::new();
        for f in flights {
            let chain = format!("{}..{}", f.base, f.tip);
            let args = ["rev-list", "--first-parent", "--reverse", &chain];
            let chain = self.repo.text(&args, None)?;
            for ((n, head), commit) in f.group.members.iter().zip(chain.lines()) {
                steps.push((*n, head.clone(), self.tree(commit)?));
            }
        }
        Ok(steps)
    }
    /// Only `landed` got onto the branch, which nobody has tested like that.
    fn partly(&self, own: &Own, train: &mut Train, landed: Vec<Member>, now: &str) {
        let down = train.ground(0, own, self.src.branch, now);
        train.requeue(down);
        train.landed.extend(landed);
        train.doubt = true;
        train.moves = 0;
        train.owe(own);
    }
    /// For a host that goes back to GitHub's queue: closes the batches of lit's own. Their pull
    /// requests are still labelled.
    pub(super) fn close_own_queue(&self) -> Result<()> {
        let name = format!("refs/heads/lit/train/{}", self.src.branch);
        let Some(lock) = &self.refs()?.get(&name).cloned() else {
            return Ok(());
        };
        self.fetch([lock.as_str()])?;
        let said = self.repo.text(&["show", "-s", "--format=%B", lock], None)?;
        let train = json::parse(&said).map_err(Error::from);
        let train = train.and_then(|v| Train::read(&v)).unwrap_or_default();
        let flights = train.flights.iter().chain(&train.control);
        let branches = flights.flat_map(|f| {
            let own = format!("lit/flight/{}/{}", self.src.branch, f.tip);
            [batch_name(&f.base, &f.tip), own]
        });
        for branch in branches.chain(train.sweep.keys().cloned()) {
            if for_a_batch(&branch, self.src.branch) {
                self.discard(&branch)?;
            }
        }
        println!("Closed lit's own queue for {}.", self.src.branch);
        self.push(vec![(name, lock.clone(), String::new())])
    }
    /// A batch of the queue that goes through GitHub's is in the way of this one: its branch is
    /// deleted, which closes its pull request, and its pull requests are still labelled.
    fn close_other_queue(&self, refs: &Refs) -> Result<bool> {
        let mut edits = Vec::new();
        for lane in ["active", "parallel"] {
            let name = format!("refs/heads/lit/{lane}/{}", self.src.branch);
            let Some(lock) = refs.get(&name) else {
                continue;
            };
            self.fetch([lock.as_str()])?;
            let said = self.repo.text(&["show", "-s", "--format=%B", lock], None)?;
            let row = json::parse(&said).unwrap_or(Value::Null);
            let batch = batch_name(&text(&row, "base"), &text(&row, "tip"));
            if for_a_batch(&batch, self.src.branch) {
                println!("Closing a batch of GitHub's queue ({batch}): its pull requests join lit's own.");
                self.discard(&batch)?;
            }
            edits.push((name, lock.clone(), String::new()));
        }
        // A pin does not say which branch its pull request is for.
        let pins = Self::pins(refs);
        if !pins.is_empty() {
            let numbers: Vec<_> = pins.iter().map(|(n, _)| *n).collect();
            let found = self.src.pull_now(&numbers, "")?;
            let here = |n: &u64| string(&found[n].0, "baseRefName") == Some(self.src.branch);
            let pins = pins.into_iter().filter(|(n, _)| here(n));
            edits.extend(pins.map(|(n, head)| (guard::pin(n), head, String::new())));
        }
        if edits.is_empty() {
            return Ok(false);
        }
        self.push(edits)?;
        Ok(true)
    }
    /// Deletes the branch of a batch, which closes its pull request.
    fn delete_branch(&self, name: &str) -> std::result::Result<(), String> {
        let path = format!("repos/{}/git/refs/heads/{name}", self.src.repository);
        match self.src.client.delete(&path) {
            Err(e) if !e.contains("does not exist") && !e.starts_with("GitHub 404") => Err(e),
            _ => Ok(()),
        }
    }
    /// The same for the other mode's branches. One that may not be deleted is left there.
    fn discard(&self, name: &str) -> Result<()> {
        match self.delete_branch(name) {
            Err(e) if passing(&e) => Err(Error::Operation(format!("Could not delete {name}: {e}"))),
            Err(e) => {
                println!("Could not delete the branch {name}: {e}");
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    /// Lets go of what held a pull request once that is over: a push, the label taken off, or time.
    fn release(
        &self,
        train: &mut Train,
        found: &guard::Pulled,
        label: &str,
        own: &Own,
        rules: &Rules,
        main: &str,
        now: &str,
    ) {
        let waits = train.held.values().any(|h| !h.setup.is_empty());
        let setup = match waits {
            true => self.setup(own, rules, main, train),
            false => String::new(),
        };
        train.held.retain(|n, h| {
            let Some((pr, _)) = found.get(n).filter(|(pr, _)| labels(pr, label)) else {
                return false; // nobody asks for it any more
            };
            let pushed = string(pr, "headRefOid") != Some(&h.head);
            if pushed || labelled_since(pr, "LabeledEvent", label, &h.at) {
                if h.returned {
                    let why = match pushed {
                        true => "it was pushed to".to_owned(),
                        false => format!("its {label} label was put on again"),
                    };
                    println!("Took #{n} back: {why}.");
                    let issue = format!("repos/{}/issues/{n}", self.src.repository);
                    let _ = self
                        .src
                        .client
                        .delete(&format!("{issue}/labels/{RETURNED}"));
                }
                return false;
            }
            let age = since(&h.at, now);
            if !h.setup.is_empty() {
                // Whoever has to report what nobody brought along can just have been down.
                return h.setup == setup && (!h.job.is_empty() || age <= MISSED);
            }
            if !h.returned {
                return age <= RETRY;
            }
            // The label may take a moment to show, and shows when it was taken off.
            let off = age > SHOWS || labelled_since(pr, "UnlabeledEvent", RETURNED, &h.at);
            let freed = h.note.is_empty() && off && !labels(pr, RETURNED);
            if freed {
                println!("Took #{n} back: its {RETURNED} label was taken off.");
            }
            !freed
        });
    }
    /// What decides whether a job is part of the test of a batch, in short.
    fn setup(&self, own: &Own, rules: &Rules, main: &str, train: &Train) -> String {
        let same = |key: &String, name: &str| key.split_once('/').is_some_and(|k| k.1 == name);
        let known = |name: &&String| train.jobs.keys().any(|key| same(key, name));
        let known: Vec<_> = rules.full.iter().filter(known).cloned().collect();
        let flows = self.id_of(main, WORKFLOWS).unwrap_or_default();
        let how = own.dispatch.as_deref().unwrap_or("");
        [&flows, how, &own.pull_checks.join(","), &known.join(",")].join(" ")
    }
    /// The Git object at `path` in `commit`, if it holds one.
    fn id_of(&self, commit: &str, path: &str) -> Option<String> {
        let name = format!("{commit}:{path}");
        let args = ["rev-parse", "--verify", "--quiet", &name];
        self.repo.text(&args, None).ok()
    }
    /// What was reported about the head of a pull request, apart from the runs of lit's own workflow.
    fn own_reports(&self, own: &Own, pr: &Value) -> Result<Reports> {
        let mut reports = match newest_commit(pr) {
            Some(commit) => self.src.reported(commit)?,
            None => Reports::default(),
        };
        let own_file = own.dispatch.as_deref();
        self.src
            .leave_out(&mut reports, own_file, &self.here.workflow);
        Ok(reports)
    }
    /// What lit makes of one pull request as read. `times`: how long the jobs of all of them took.
    fn source(
        &self,
        n: u64,
        pr: &Value,
        reports: Reports,
        label: &str,
        own: &Own,
        rules: &Rules,
        flows: &Flows,
        train: &mut Train,
        times: &Took,
        now: &str,
    ) -> Result<Source> {
        let head = text(pr, "headRefOid");
        let commit = newest_commit(pr);
        // What ran on its head can have been for another, into another branch, open or not.
        let twin = |c: &Value| {
            let all = c.get("associatedPullRequests")?.get("nodes")?;
            let head = |p: &&Value| string(p, "headRefOid") == Some(&head);
            let mut all = all.array().ok()?.iter().filter(head);
            Some(all.any(|p| count(p, "number") != n))
        };
        let moved = pr
            .get("timelineItems")
            .and_then(|t| t.get("nodes")?.array().ok())
            .is_none_or(|events| !events.is_empty());
        let landing = self.src.says(&rules.lands, &reports);
        let alone =
            !moved && commit.and_then(twin) == Some(false) && landing.as_ref().is_some_and(passed);
        let mut standing = self.standing(
            n,
            pr,
            label,
            own,
            rules,
            flows,
            train,
            &reports,
            &times.most,
            now,
        )?;
        // GitHub merges nothing that its rules do not allow, but it takes a push of lit's.
        let unknown = matches!(standing, Standing::Ready(_))
            && string(pr, "mergeStateStatus") == Some("UNKNOWN");
        let unsure = unknown && own.land == Land::Push && !rules.none;
        // GitHub forgets what it said of a pull request whenever the branch moves. lit does not.
        if let (true, Some((_, said))) = (unknown, train.notes.get(&n)) {
            if said == BLOCKED || said == &conflict(self.src.branch) {
                standing = Standing::Doubtful(said.clone());
            }
        }
        let unsettled = self.src.unsettled.borrow().contains(&n);
        // GitHub starts no check for one that conflicts with the branch, and has to find that out first.
        if !unsettled && string(pr, "mergeStateStatus") == Some("UNKNOWN") {
            if let Standing::Silent(why) = standing {
                standing = Standing::Doubtful(why);
            }
        }
        if unsettled {
            standing = match standing {
                Standing::Silent(why) | Standing::Doubtful(why) => Standing::Out(why, true),
                Standing::Ready(_) if unsure => Standing::Out(
                    "GitHub does not say whether it may be merged. lit looks again on its next pass"
                        .into(),
                    true,
                ),
                as_it_is => as_it_is,
            };
        }
        let theirs = self.src.elsewhere(&rules.boards, &reports, flows);
        let waits = standing == Standing::Waiting;
        let lags = match waits {
            true => self.lags(n, train, rules, &theirs, &reports, flows, times, now),
            false => None,
        };
        let tells = waits && lags.is_none() && self.src.open(&reports).is_some();
        Ok(Source {
            standing,
            unsure,
            branch: text(pr, "headRefName"),
            author: pr
                .get("author")
                .and_then(|a| string(a, "login"))
                .unwrap_or("ghost")
                .to_owned(),
            ran: self.src.all_ran(&rules.lands, &reports, flows),
            theirs,
            lags,
            tells,
            reports,
            alone,
            head,
        })
    }
    /// What the pull request `n` waits for if nobody can say when that comes. Somebody else's check
    /// counts once its own are over for a while: a person can have to answer first.
    fn lags(
        &self,
        n: u64,
        train: &Train,
        rules: &Rules,
        theirs: &Elsewhere,
        reports: &Reports,
        flows: &Flows,
        times: &Took,
        now: &str,
    ) -> Option<(String, Lag)> {
        let check = &rules.boards;
        let mut work = self.src.at_work(check, reports, flows);
        work.retain(|(job, _)| !job.starts_with(&judge::key(OUTSIDE, "")));
        let hangs = |(job, at): &&(String, String)| {
            let known = train.jobs.get(job).max(times.most.get(job));
            known.is_some_and(|took| since(at, now) >= 2 * SILENT.max(*took as i64))
        };
        if let Some((job, _)) = work.iter().find(hangs) {
            return Some((judge::name_in(job).to_owned(), Lag::Hangs));
        }
        let last = match theirs.over.as_str() {
            "" => train.quiet.get(&n).map_or(now, |quiet| &quiet.first),
            over => over,
        };
        let rests = since(last, now);
        if !work.is_empty() || rests < SILENT {
            return None;
        }
        if let Some(open) = self.src.awaited(check, reports, flows).first() {
            return Some(((*open).to_owned(), Lag::Rests));
        }
        let name = theirs.owed.first()?;
        if theirs.first.is_empty() || self.src.open(reports).is_some() {
            return None;
        }
        let least = [guard::OUTSIDE, guard::POSTED].map(|file| judge::key(file, name));
        let least = { least.iter() }.filter_map(|key| times.least.get(key));
        let late = match train.usual(name).or(least.min().copied()) {
            Some(usual) => since(&theirs.first, now) >= 2 * usual as i64,
            None => rests >= train.took as i64,
        };
        Some((name.clone(), if late { Lag::Late } else { Lag::Rests }))
    }
    fn standing(
        &self,
        n: u64,
        pr: &Value,
        label: &str,
        own: &Own,
        rules: &Rules,
        flows: &Flows,
        train: &mut Train,
        reports: &Reports,
        times: &Times,
        now: &str,
    ) -> Result<Standing> {
        let head = string(pr, "headRefOid").unwrap_or("");
        let branch = self.src.branch;
        let out = |why: String, tell: bool| Ok(Standing::Out(why, tell));
        if let Some(why) = self.src.barred(pr, head)? {
            let name = string(pr, "headRefName").unwrap_or("");
            let here =
                string(pr, "state") == Some("OPEN") && string(pr, "baseRefName") == Some(branch);
            return match why {
                _ if here && flag(pr, "isDraft") => out("it is still a draft".into(), false),
                _ if why.contains("another repository") => out("it comes from another repository, and lit lands only what is in this one. Merge it by hand".into(), true),
                _ if name.starts_with(guard::PREFIX) || name.starts_with("lit/") => out(format!("its branch `{}` has a name of the kind that lit gives its own. Open it again from a branch with another name", clean(name)), true),
                _ => out(why.replacen("source", "it", 1), why.contains("review threads")),
            };
        }
        if !labels(pr, label) {
            return out(format!("it no longer carries the {label} label"), false);
        }
        if train.landed.iter().any(|(m, h)| *m == n && h == head) {
            return out(
                "it has landed, and GitHub is still closing it".into(),
                false,
            );
        }
        if let Some(held) = train.held.get(&n) {
            return out(held.why.clone(), !held.returned);
        }
        if !approved(pr)? {
            return out("it still needs an approving review".into(), false);
        }
        let state = string(pr, "mergeStateStatus").unwrap_or("");
        if state == "DIRTY" {
            // GitHub tells nobody about this.
            return out(conflict(branch), true);
        }
        if state == "BEHIND" && (own.land != Land::Push || rules.hidden) {
            let so = match own.land {
                Land::Push => "GitHub does not show whether more than that is missing",
                _ => "GitHub would not merge it after the others",
            };
            return out(format!("{branch} asks for branches to be up to date before merging, so {so}. Turn that rule off: lit tests the exact result instead"), true);
        }
        let check = &rules.boards.label;
        let open = self.src.open(reports);
        // A job that is at work goes by what is known of it, and anything else by when it was asked for.
        let work = self.src.at_work(&rules.boards, reports, flows);
        let slow = { work.iter() }.find(|(job, at)| since(at, now) >= train.allows(job, times));
        let slow = slow.map(|(job, at)| {
            let job = clean(judge::name_in(job));
            format!("`{job}` has run since {at}, far longer than usual")
        });
        let idle = work.is_empty();
        let waits = |train: &Train, at: &str| match (&slow, idle) {
            (Some(_), _) => false,
            (None, false) => true,
            (None, true) => since(at, now) < train.bears(at),
        };
        let said = self.src.says(&rules.boards, reports);
        // Where no job has begun, GitHub does not say since when that is.
        let unbegun = said.as_ref().is_some_and(|row| {
            matches!(string(row, "state"), Some("PENDING" | "EXPECTED"))
                && string(row, "createdAt").unwrap_or("").is_empty()
        });
        if said.is_some() && !unbegun {
            train.quiet.remove(&n);
        } else if train.quiet.get(&n).is_none_or(|quiet| quiet.head != head) {
            let quiet = Quiet {
                head: head.to_owned(),
                first: now.to_owned(),
                since: String::new(),
            };
            train.quiet.insert(n, quiet);
        }
        let row = match said {
            Some(row) if unbegun => with(&row, "createdAt", train.quiet[&n].first.as_str().into())?,
            Some(row) => row,
            None => {
                let quiet = train.quiet.get_mut(&n).unwrap();
                let missing = self.src.missing(&rules.boards, reports);
                let comes = |job: &guard::Job| judge::can_come(&missing, job, flows, branch);
                if let Some(open) = self.src.open_of(reports, comes) {
                    quiet.since.clear();
                    let first = quiet.first.clone();
                    if waits(train, &first) {
                        return Ok(Standing::Waiting);
                    }
                    let silent = self.src.silent(&rules.boards, reports);
                    let why = || {
                        format!("{silent} not reported on its newest commit since lit looked at {first}, and `{open}` is still not over there")
                    };
                    return out(slow.unwrap_or_else(why), true);
                }
                if quiet.since.is_empty() {
                    quiet.since = now.to_owned();
                }
                let age = since(&quiet.since, now);
                // A workflow can skip a pull request for the files it changes. The run that tests a
                // batch has no such filter.
                let resting = own.dispatch.is_some() && age >= ABSENT;
                let rest = || {
                    self.src
                        .says_at_rest(&rules.boards, reports, &quiet.since)
                        .filter(|_| resting)
                };
                match rest() {
                    Some(row) => row,
                    None => {
                        let hint = self.src.hint(&rules.boards, reports);
                        let silent = self.src.silent(&rules.boards, reports);
                        let why = format!("{silent} not reported on its newest commit, and nothing runs there. A check counts under its exact name, and it has to run for this pull request{hint}");
                        return Ok(match age < SILENT {
                            true => Standing::Silent(why),
                            false => Standing::Out(why, true),
                        });
                    }
                }
            }
        };
        let at = string(&row, "createdAt").unwrap_or("");
        match string(&row, "state").unwrap_or("") {
            _ if passed(&row) => {
                // GitHub knows rules that lit cannot see, and takes a moment to apply them.
                if state != "BLOCKED" || rules.closed {
                    Ok(Standing::Ready(at.to_owned()))
                } else if since(at, now) < SILENT {
                    Ok(Standing::Doubtful(BLOCKED.into()))
                } else {
                    out(BLOCKED.into(), true)
                }
            }
            "PENDING" | "EXPECTED" => {
                if waits(train, at) {
                    Ok(Standing::Waiting)
                } else {
                    let why = || {
                        let open = self.src.awaited(&rules.boards, reports, flows);
                        let open: Vec<_> = open.iter().map(|w| format!("`{}`", clean(w))).collect();
                        let (what, has) = match open.len() {
                            0 => (format!("`{check}`"), "has"),
                            1 => (open.concat(), "has"),
                            _ => (open.join(" and "), "have"),
                        };
                        format!("{what} {has} waited since {at}, far longer than usual")
                    };
                    out(slow.unwrap_or_else(why), true)
                }
            }
            "FAILURE" | "ERROR" => out(format!("`{check}` failed on it"), false),
            // GitHub skips what follows a job that was cancelled while others still end.
            _ if open.is_some() && waits(train, at) => Ok(Standing::Waiting),
            state => {
                let state = state.to_ascii_lowercase().replace('_', " ");
                out(
                    format!("`{check}` was {state}, which proves nothing. Run it again"),
                    true,
                )
            }
        }
    }
    fn silence(&self, own: &Own, flight: &Flight, silent: i64) -> String {
        let batch = short(&flight.tip);
        let waited = silent / 60;
        match &own.dispatch {
            Some(w) => format!("Batch {batch} has waited {waited} minutes for `{w}` to start. Is GitHub Actions switched on, does that workflow have a `workflow_dispatch:` trigger and no mistake in it, and are there minutes left?"),
            None => format!("Batch {batch} has waited {waited} minutes and no check has started on its pull request. Checks do not start for a pull request opened with a workflow's own GITHUB_TOKEN: use an App's token, or --dispatch."),
        }
    }

    /// What becomes of the first flight after its test failed.
    fn failed(&self, own: &Own, train: &mut Train, seen: &Seen, now: &str) -> Result<()> {
        let mut down = train.ground(0, own, self.src.branch, now);
        let flight = down.remove(0);
        let mut group = flight.group;
        group.failed = seen.names(|d| d.failed);
        // Whether the branch by itself passes what failed here.
        let sure = self.at_fault(own, train, &flight.base, &group.failed, now)?;
        if train.broken.is_some() {
            // Those behind it flew before anybody knew that, and prove as little.
            for f in &mut down {
                f.group.accuse(BROKEN.into(), now);
            }
        }
        train.requeue(down);
        let batch = short(&flight.tip);
        let names = list(&group.members);
        let alone = group.members.len() == 1;
        if let Some(broken) = train.broken.as_ref().filter(|_| !sure) {
            // Nothing here says who is at fault. Whoever repairs the branch still gets through: only
            // what boarded after that was known may hold a repair, so look for it there.
            println!("Batch {batch} failed with {names}, as the branch does by itself.");
            if alone || since(&flight.started, &broken.first) >= 0 {
                group.accuse(BROKEN.into(), now);
                train.suspects.push(group);
            } else {
                train.split(&group, 0);
            }
            return Ok(());
        }
        // Nobody has tested what this one stood on, so look at that at the same time.
        train.doubt |= !sure;
        let record = object([
            ("base", flight.base.as_str().into()),
            ("tip", flight.tip.as_str().into()),
            ("red", train.red.clone()),
        ]);
        let (named, pending, why, tests) =
            self.blame(0, &record, &group.members, Some(&seen.row), None, vec![])?;
        if !alone {
            println!("Batch {batch} failed with {names}: {why}.");
            // One that a failing test names flies alone, and is out if that fails too.
            let named = named.into_iter().map(|m| Group {
                reds: 1,
                ..Group::of(vec![m])
            });
            let mut groups: Vec<_> = named.collect();
            for g in &pending {
                groups.push(Group::of(members(g)?));
            }
            groups.append(&mut train.suspects);
            train.suspects = groups;
            return Ok(());
        }
        group.reds += 1;
        if group.reds < REDS {
            println!(
                "{names} failed alone in batch {batch}. It flies once more, after the others."
            );
            train.suspects.push(group);
            return Ok(());
        }
        let tests: Vec<_> = tests.iter().map(|t| clean(t)).collect();
        let head = &group.members[0].1;
        let note = sent_back(self.src.branch, &flight.base, head, &seen.row, &tests);
        group.accuse(note, now);
        // Nobody goes back for what the branch does by itself.
        if train.streak == 0 && sure {
            return self.give_back(train, group, now);
        }
        println!(
            "{names} failed again. Testing {} by itself before it goes back to its author.",
            self.src.branch
        );
        train.suspects.push(group);
        Ok(())
    }
    /// Whether what `failed` for someone is their own fault: the branch at `commit` passes it by
    /// itself, or has no such job.
    fn at_fault(
        &self,
        own: &Own,
        train: &Train,
        commit: &str,
        failed: &Names,
        now: &str,
    ) -> Result<bool> {
        let new = self.new_in(own, commit, failed)?;
        let rest: Names = failed.difference(&new).cloned().collect();
        let theirs = !failed.is_empty() && rest.is_empty();
        Ok(theirs || train.sure(&self.tree(commit)?, &rest, now))
    }
    /// Those of `jobs` that the workflows of the branch at `commit` do not have.
    fn new_in(&self, own: &Own, commit: &str, jobs: &Names) -> Result<Names> {
        let (flows, event) = (self.flows(commit)?, own.event(self.src.branch));
        let new = |key: &&String| {
            let (file, name) = key.split_once('/').unwrap_or(("", key));
            let a_job = !matches!(file, "" | guard::POSTED | guard::OUTSIDE);
            let there = |flow: &Workflow| !flow.named(name, event).is_empty();
            a_job && !flows.get(file).is_some_and(there)
        };
        Ok(jobs.iter().filter(new).cloned().collect())
    }
    /// What becomes of the first flight when its test passed without `job`. Whoever brought that job
    /// along waits until the tests of batches are set up another way, and the others fly again. The
    /// reason.
    fn untested(
        &self,
        own: &Own,
        rules: &Rules,
        train: &mut Train,
        job: &str,
        sources: &SourceMap,
        main: &str,
        now: &str,
    ) -> String {
        let mut down = train.ground(0, own, self.src.branch, now);
        let flight = down.remove(0);
        train.requeue(down);
        let batch = short(&flight.tip);
        let all = flight.group.members;
        let brought = |(n, _): &Member| sources[n].ran.iter().any(|(_, name)| name == job);
        let (mut held, mut others): (Vec<_>, Vec<_>) = all.into_iter().partition(brought);
        // Somebody else than this repository's workflows can be the one to report it.
        let a_job = |(file, name): &(String, String)| name == job && file != OUTSIDE;
        let ours = { held.iter() }.any(|(n, _)| sources[n].ran.iter().any(a_job));
        let mut lands = rules.lands.names.iter();
        let theirs = !ours && lands.any(|(kind, name)| name == job && kind.foreign());
        let whole = held.is_empty() || theirs || rules.full.iter().any(|name| name == job);
        if whole {
            held.append(&mut others);
        }
        // Or it is a job of a workflow that someone added since, and that of lit does not know.
        let flows = self.flows(&flight.tip).unwrap_or_default();
        let apart = own.dispatch.as_ref().and_then(|home| {
            let calls = flows.get(home)?.files();
            let ran = { held.iter() }.flat_map(|(n, _)| &sources[n].ran);
            let mut files = ran.filter(|it| a_job(it)).map(|(file, _)| file.as_str());
            let missed =
                |file: &&str| *file != guard::POSTED && calls.iter().all(|w| w.file != *file);
            let file = files.find(missed)?;
            Some(format!(
                "that test is a run of `{home}`, which does not call `{file}`"
            ))
        });
        let how = apart.unwrap_or_else(|| match own.dispatch {
            Some(_) if theirs => "whoever reports it has to do so for the branch that lit pushes for a batch, too",
            None if theirs => "whoever reports it has to do so for the pull request that lit opens for a batch, too",
            Some(_) => "lit starts that test with `workflow_dispatch`, so a condition on the event or on a label often is the reason",
            None => "that test runs for a pull request that lit opens, so a condition on its author or on a label often is the reason",
        }.to_owned());
        // GitHub holds a pull request to what the branch requires, so lit does that with a batch.
        let wide = own.about_pull("", job) && rules.lands.job(job);
        let full = if wide {
            ", by its whole name since the branch requires it"
        } else {
            ""
        };
        let why = if job.is_empty() {
            let but = match own.pull_checks.is_empty() {
                true => "",
                false => ", apart from what `--pr-check` or `pr-checks` sets aside",
            };
            format!("no job ran in the test of batch {batch}{but}, so nothing tested it ({how})")
        } else if whole {
            format!("the test of batch {batch} passed without `{job}`, which had to be part of it ({how})")
        } else {
            format!("`{job}` ran for it, but not in the test of batch {batch}, so that one is untested ({how}). If `{0}` has no such job any more, bring this pull request up to date with it. If this job is about the pull request itself, such as its title, lit has to be told so with `--pr-check`, or `pr-checks` in its workflow{full}", self.src.branch)
        };
        let said = format!("{} cannot land: {why}.", list(&held));
        let setup = self.setup(own, rules, main, train);
        for (n, head) in held {
            let held = Held {
                head,
                why: why.clone(),
                at: now.to_owned(),
                setup: setup.clone(),
                job: if whole { String::new() } else { job.to_owned() },
                ..Held::default()
            };
            train.held.insert(n, held);
        }
        if flight.suspect && !others.is_empty() {
            train.suspects.insert(0, Group::of(others));
        }
        said
    }
    /// Sends `group` back to its author with the comment it is accused with.
    fn give_back(&self, train: &mut Train, group: Group, now: &str) -> Result<()> {
        for (n, head) in group.members {
            println!("Sending #{n} back to its author at {}.", short(&head));
            train.streak += 1;
            train.tally(1, 1)?;
            let held = Held {
                head,
                why: "it went back to its author".into(),
                at: now.to_owned(),
                returned: true,
                note: group.accused.clone(),
                ..Held::default()
            };
            train.held.insert(n, held);
        }
        Ok(())
    }
    /// What becomes of the first flight when its test ended without an answer.
    fn unanswered(&self, own: &Own, train: &mut Train, why: &str, seen: &Seen, now: &str) {
        let branch = self.src.branch;
        let mut down = train.ground(0, own, branch, now);
        let flight = down.remove(0);
        train.requeue(down);
        train.slower(&seen.slow);
        // That can take long again, and what is ready has waited for it all the time.
        train.fresh_next = true;
        let mut group = flight.group;
        println!(
            "The test of batch {} with {} gave no answer: {why}.",
            short(&flight.tip),
            list(&group.members)
        );
        group.voids += 1;
        if group.members.len() > 1 {
            train.split(&group, VOIDS - 1);
        } else if group.voids < VOIDS {
            train.suspects.insert(0, group);
        } else {
            // No proof against it, so see first whether the branch by itself gets an answer.
            let link = Some(&seen.page).filter(|l| !l.is_empty());
            let link = link.map_or(String::new(), |l| format!(" ([last run]({l}))"));
            let note = format!("lit sent this pull request back: merged into `{branch}` with nothing else, its test gave no answer {VOIDS} times ({why}){link}, while the test of `{branch}` by itself did. A test that never ends is a usual reason.\n\nPush to this branch and lit takes it again, or take off the `{RETURNED}` label to have this same commit tried once more.\n");
            group.accuse(note, now);
            train.suspects.push(group);
        }
    }
    /// What the test of the branch by itself says about those it holds up. True when it said
    /// something.
    fn sound(
        &self,
        own: &Own,
        train: &mut Train,
        control: &Flight,
        seen: &Seen,
        main: &str,
        now: &str,
    ) -> Result<bool> {
        let branch = self.src.branch;
        let bad = match &seen.verdict {
            Verdict::Red => Some("fails"),
            Verdict::Void(_) => Some("gives no answer"),
            Verdict::Green | Verdict::Short(_) => None,
            // A workflow can pass over a pull request that changes nothing.
            Verdict::Unseen if own.dispatch.is_none() && since(&control.started, now) >= SILENT => {
                None
            }
            Verdict::Unseen | Verdict::Running => return Ok(false),
        };
        let at = short(&control.base);
        let tree = self.tree(&control.base)?;
        let mut passed = seen.names(|d| d.ran && !d.failed);
        train.control = None;
        train.drop_branch(control, own, branch, now);
        train.slower(&seen.slow);
        if let Some(what) = bad {
            println!("The test of {branch} by itself {what} at {at}.");
            let parent = ["rev-parse", &format!("{}^", control.tip)];
            let since = self.repo.text(&parent, None)?;
            let mut broken = train.broken.take().unwrap_or_else(|| Broken {
                commit: control.base.clone(),
                first: now.to_owned(),
                since,
                ..Broken::default()
            });
            broken.at = now.to_owned();
            broken.reds += 1;
            broken.fails.append(&mut seen.names(|d| d.failed));
            broken.passes.append(&mut passed);
            broken.passes.retain(|job| !broken.fails.contains(job));
            // Once can be chance, so it is tested again at once. Until then nobody pays for it.
            train.doubt = broken.reds < REDS;
            train.broken = Some(broken);
            for mut group in std::mem::take(&mut train.suspects) {
                // Where what failed for these passes here, it is their own.
                match self.at_fault(own, train, &control.base, &group.failed, now)? {
                    true if group.accused == BROKEN => group.accuse(String::new(), ""),
                    true if group.grounded() => {
                        self.give_back(train, group, now)?;
                        continue;
                    }
                    false if !group.grounded() => group.accuse(BROKEN.into(), now),
                    _ => {}
                }
                train.suspects.push(group);
            }
            return Ok(true);
        }
        train.doubt = false;
        let here = control.base == main;
        if seen.verdict == Verdict::Green {
            println!("Nothing is wrong with {branch} by itself at {at}.");
            if here {
                // It was compared with what passed last (see `control`), so what it skipped still does.
                let before = train
                    .proven
                    .as_ref()
                    .map_or(String::new(), |p| p.tree.clone());
                let proof = Proof {
                    commit: control.base.clone(),
                    tree,
                    at: now.to_owned(),
                    jobs: passed,
                };
                train.prove(proof, &before);
                passed = train
                    .proven
                    .as_ref()
                    .map_or(Names::new(), |p| p.jobs.clone());
            }
        } else {
            println!("No test runs for {branch} by itself at {at}.");
        }
        if train.broken.is_some() {
            train.forgive();
        }
        let all = std::mem::take(&mut train.suspects);
        let guilty = |g: &Group| if here { g.grounded() } else { g.silent() };
        let (accused, rest): (Vec<_>, _) = all.into_iter().partition(guilty);
        train.suspects = rest;
        for mut group in accused {
            let new = self.new_in(own, &control.base, &group.failed)?;
            let open = group
                .failed
                .difference(&passed)
                .filter(|j| !new.contains(*j));
            let open: Vec<_> = open.collect();
            if !open.is_empty() {
                let jobs = open.iter().map(|key| judge::name_in(key));
                let jobs: Vec<_> = jobs.map(|name| format!("`{}`", clean(name))).collect();
                let open = format!("\n\nThe test of `{branch}` by itself passed without {}, so lit cannot say whether that passes there.\n\nPush ", jobs.join(", "));
                group.accused = group.accused.replacen("\n\nPush ", &open, 1);
            }
            self.give_back(train, group, now)?;
        }
        train.streak = 0;
        Ok(true)
    }

    /// Lands the first `count` flights, in whose test the jobs `passed` did.
    fn land_first(
        &self,
        own: &Own,
        lock: &str,
        main: &str,
        mut train: Train,
        count: usize,
        passed: &Names,
        sources: &SourceMap,
        now: &str,
    ) -> Result<Next> {
        let branch = self.src.branch;
        let flights: Vec<_> = train.flights[..count].to_vec();
        let tip = flights[count - 1].tip.clone();
        let aboard: Vec<Member> = flights
            .iter()
            .flat_map(|f| f.group.members.clone())
            .collect();
        for (n, _) in &aboard {
            train.heed(&sources[n].theirs.took);
        }
        if own.land == Land::Push {
            let before = train.clone();
            self.arrived(own, &mut train, count, &tip, Some(passed), now)?;
            let mut edits = vec![(self.target.clone(), main.to_owned(), tip.clone())];
            // Changes nothing, and refuses the push if someone pushed to a pull request since.
            for (n, head) in &aboard {
                let name = format!("refs/heads/{}", sources[n].branch);
                edits.push((name, head.clone(), head.clone()));
            }
            edits.push(self.stored(lock, &tip, &train)?);
            return match self.push_landing(&edits, &tip)? {
                None => {
                    self.saved.set(true);
                    self.announce(&flights, sources);
                    Ok(Next::Again)
                }
                Some(why) if why.contains(WITHHELD) => {
                    self.unpushable(own, lock, main, before, why, now)
                }
                Some(why) => Err(hold(format!(
                    "{branch} refused batch {}, which passed: {why}. Let lit's App bypass that rule, or let GitHub merge (--land merge or --land squash).",
                    short(&tip)
                ))),
            };
        }
        let merged = self.merge_each(own, main, &flights)?;
        if merged.count == aboard.len() && merged.stopped.is_none() {
            self.arrived(own, &mut train, count, &merged.at, Some(passed), now)?;
            self.announce(&flights, sources);
        } else if merged.count > 0 {
            match merged.count < aboard.len() {
                true => println!("Only {} of {} landed, so {branch} holds a part of a batch that was tested as a whole. lit tests {branch} by itself now.", merged.count, aboard.len()),
                false => println!("{} landed on top of something that nobody has tested. lit tests {branch} by itself now.", list(&aboard)),
            }
            self.partly(own, &mut train, aboard[..merged.count].to_vec(), now);
        } else {
            let down = train.ground(0, own, branch, now);
            train.requeue(down);
        }
        if let Some((why, at)) = merged.stopped {
            println!("The landing stopped: {why}.");
            if let Some((n, head)) = at.map(|i| aboard[i].clone()) {
                let held = Held {
                    head,
                    why,
                    at: now.to_owned(),
                    ..Held::default()
                };
                train.held.insert(n, held);
            }
        }
        let after = self.own_refs()?;
        let main = after.get(&self.target).map_or(main, String::as_str);
        self.fetch([main])?;
        self.save(lock, main, &train, vec![])?;
        Ok(Next::Again)
    }
    /// Pushes a landing; the reason if the branch does not take it.
    fn push_landing(&self, edits: &[Edit], tip: &str) -> Result<Option<String>> {
        let mut args = self.push_args(edits);
        args.insert(2, "--porcelain".into());
        let done = self.repo.output_env(&args, None, &[("LC_ALL", "C")])?;
        if done.status.success() {
            return Ok(None);
        }
        // The answer can get lost after the push went through.
        if self.own_refs()?.get(&self.target).map(String::as_str) == Some(tip) {
            return Ok(None);
        }
        let said = String::from_utf8_lossy(&done.stderr);
        let report = String::from_utf8_lossy(&done.stdout);
        if self.in_the_way() {
            return Err(no_room(&direct::refusal(&said)));
        }
        match declined(&report, &said, &self.target) {
            Some(why) => Ok(Some(why)),
            None => {
                let why = direct::refusal(&said);
                Err(Error::Operation(format!("Could not land: {why}")))
            }
        }
    }
    /// The first of `steps` that GitHub, which merges one after the other, cannot turn into the tree
    /// that lit tests: with squash merges one that builds on another in the same batch, for example.
    fn misfit(
        &self,
        own: &Own,
        main: &str,
        steps: &[(u64, String, String)],
    ) -> Result<Option<usize>> {
        let mut at = main.to_owned();
        for (i, (_, head, tree)) in steps.iter().enumerate() {
            let merged = self
                .repo
                .output(&["merge-tree", "--write-tree", &at, head], None)?;
            let made = String::from_utf8_lossy(&merged.stdout).into_owned();
            if !merged.status.success() || made.lines().next() != Some(tree) {
                return Ok(Some(i));
            }
            let mut args = vec!["-c", "user.name=lit", "-c", "user.email=batch@localhost"];
            args.extend(["commit-tree", tree, "-p", &at]);
            if own.land != Land::Squash {
                args.extend(["-p", head]);
            }
            args.extend(["-m", "Stands in for GitHub's merge"]);
            at = self.repo.text(&args, None)?;
        }
        Ok(None)
    }
    /// Has GitHub merge the pull requests of `flights` in order.
    fn merge_each(&self, own: &Own, main: &str, flights: &[Flight]) -> Result<Merged> {
        let squash = own.land == Land::Squash;
        let branch = self.src.branch;
        let steps = self.steps(flights)?;
        let stopped = |count, why: String, by| Merged {
            count,
            at: String::new(),
            stopped: Some((why, by)),
        };
        if let Some(i) = self.misfit(own, main, &steps)? {
            let why = format!("merged after the others, it no longer gives what was tested. Bring it up to date with {branch}");
            return Ok(stopped(0, why, Some(i)));
        }
        let (mut at, mut last) = (main.to_owned(), String::new());
        for (i, (n, head, tree)) in steps.iter().enumerate() {
            // GitHub merges onto whatever the branch holds, so make sure of that each time. For a
            // moment it can still show what was there before the last merge.
            let still = || {
                for wait in [1, 2, 0] {
                    match self.head()? {
                        Some(now) if now == at => return Ok(true),
                        Some(now) if now == last && wait > 0 => pause(wait),
                        _ => break,
                    }
                }
                Ok(false)
            };
            let merged = match self.merge_one(*n, head, squash, still)? {
                Ok(merged) => merged,
                Err((why, its)) => return Ok(stopped(i, why, its.then_some(i))),
            };
            self.fetch([merged.as_str()])?;
            let parent = self
                .repo
                .text(&["rev-parse", &format!("{merged}^1")], None)?;
            if parent != at || self.tree(&merged)? != *tree {
                let why = format!("{branch} moved while the batch landed");
                return Ok(stopped(i + 1, why, None));
            }
            last = std::mem::replace(&mut at, merged);
        }
        Ok(Merged {
            count: steps.len(),
            at,
            stopped: None,
        })
    }
    /// The commit the branch is at now.
    fn head(&self) -> Result<Option<String>> {
        let args = ["ls-remote", "--heads", &self.url, &self.target];
        let found = self.repo.text(&args, None)?;
        Ok(found.split_once('\t').map(|(oid, _)| oid.to_owned()))
    }
    /// The merge commit, or why GitHub would not make it, and whether that is the pull request's
    /// own fault. `still`: whether the branch is where it has to be for that.
    fn merge_one(
        &self,
        n: u64,
        head: &str,
        squash: bool,
        still: impl Fn() -> Result<bool>,
    ) -> Result<std::result::Result<String, (String, bool)>> {
        let page = format!("repos/{}/pulls/{n}", self.src.repository);
        let method = if squash { "squash" } else { "merge" };
        let (mut said, mut knew) = (String::new(), false);
        // Right after a merge GitHub is still working out whether the next one can be merged. Where many
        // are open that takes it a while.
        for (i, wait) in [1, 1, 2, 3, 5, 5, 10, 15, 20, 0].into_iter().enumerate() {
            if !still()? {
                let why = format!("someone else pushed to {}", self.src.branch);
                return Ok(Err((why, false)));
            }
            let body = object([("sha", head.into()), ("merge_method", method.into())]);
            match self.src.client.put(&format!("{page}/merge"), body) {
                Ok(done) => return Ok(Ok(done.field("sha")?.string()?.to_owned())),
                Err(e) => said = e,
            }
            let settling = ["Base branch was modified", "not mergeable"];
            let settling = settling.iter().any(|s| said.contains(s));
            if !passing(&said) && !settling || i >= 5 && knew {
                break;
            }
            pause(wait);
            // The answer can get lost after GitHub merged it.
            let pr = self.src.client.get(&page)?;
            if flag(&pr, "merged") {
                return Ok(Ok(pr.field("merge_commit_sha")?.string()?.to_owned()));
            }
            knew = !settling || pr.get("mergeable").is_some_and(|v| *v != Value::Null);
            if wait == 0 && !knew {
                let why = format!("GitHub has yet to work out whether #{n} can be merged");
                return Ok(Err((why, false)));
            }
        }
        if said.starts_with("GitHub 409") {
            return Ok(Err((format!("#{n} was pushed to"), false)));
        }
        if passing(&said) {
            return Err(Error::Operation(said));
        }
        let why = said.split_once(": ").map_or(said.as_str(), |(_, w)| w);
        let why = clean(why.trim_end_matches('.'));
        if why.contains("Cannot update this protected ref") {
            return Err(hold(format!("{} takes no merges now ({why}). A rule there, \"Restrict updates\", lets only some people and apps change it. What has passed lands once that rule is off, or once lit's App may bypass it.", self.src.branch)));
        }
        if why.contains(WITHHELD) {
            return Ok(Err((BY_HAND.to_owned(), true)));
        }
        if why.contains("not allowed on this repository") {
            return Err(hold(format!("GitHub does not land this way ({why}). Allow it in the repository's settings, or choose another --land.")));
        }
        Ok(Err((format!("GitHub does not merge it ({why})"), true)))
    }
    /// Takes the first `count` flights off the train: their pull requests are on the branch, which is
    /// at `commit` with them. `passed`: the jobs of their test that did, if lit saw it pass.
    fn arrived(
        &self,
        own: &Own,
        train: &mut Train,
        count: usize,
        commit: &str,
        passed: Option<&Names>,
        now: &str,
    ) -> Result<()> {
        let branch = self.src.branch;
        // GitHub needs a moment to see that a batch's own pull request is merged; one whose branch
        // is gone before that shows as closed.
        let due = match own.dispatch {
            Some(_) => now.to_owned(),
            None => later(now, 60)?,
        };
        // What failed on the branch by itself still may if none of these was about that.
        let broken = train.broken.as_ref();
        train.doubt = match passed {
            Some(passed) => broken.is_some_and(|b| !b.fails.is_subset(passed)),
            None => true,
        };
        if let Some(passed) = passed {
            let base = self.tree(&train.flights[0].base)?;
            let proof = Proof {
                commit: commit.to_owned(),
                tree: self.tree(&train.flights[count - 1].tip)?,
                at: now.to_owned(),
                jobs: passed.clone(),
            };
            train.prove(proof, &base);
        }
        for f in train.flights.drain(..count).collect::<Vec<_>>() {
            // One that lands on the test of its pull request alone has no branch.
            if f.asks > 0 {
                let swept = Swept {
                    tip: f.tip.clone(),
                    due: due.clone(),
                    dropped: false,
                };
                train.sweep.insert(f.branch(own, branch), swept);
            }
            train.tally(0, f.group.members.len())?;
            train.landed.extend(f.group.members);
        }
        let extra = train.landed.len().saturating_sub(50);
        train.landed.drain(..extra);
        train.streak = 0;
        train.moves = 0;
        train.forgive();
        train.owe(own);
        Ok(())
    }
    fn announce(&self, flights: &[Flight], sources: &SourceMap) {
        let end = now().ok();
        for f in flights {
            let m = &f.group.members;
            let green: Map = m
                .iter()
                .filter_map(|(n, _)| match &sources.get(n)?.standing {
                    Standing::Ready(at) => Some((n.to_string(), at.as_str().into())),
                    _ => None,
                })
                .collect();
            let row = object([
                ("started", f.started.as_str().into()),
                ("source_green_at", Value::Object(green)),
            ]);
            log_round(&row, end.as_deref(), true);
            println!(
                "Landed batch {} directly on {} with {} source PRs: {}.",
                short(&f.tip),
                self.src.branch,
                m.len(),
                list(m)
            );
            let flight = format!("Batch {}", short(&f.tip));
            self.landed_notes(&flight, &row, m, end.as_deref());
        }
    }
    /// A flight for a pull request whose own check already tested what would land.
    fn solo(
        &self,
        own: &Own,
        rules: &Rules,
        train: &Train,
        labelled: &[u64],
        sources: &SourceMap,
        main: &str,
        now: &str,
    ) -> Result<Option<Flight>> {
        let known = train.known();
        let fit: Vec<_> = labelled
            .iter()
            .filter(|n| !known.contains(n) && sources[n].ready() && sources[n].alone)
            .collect();
        if fit.is_empty() {
            return Ok(None);
        }
        let heads: Vec<_> = fit.iter().map(|n| sources[n].head.as_str()).collect();
        let current = self.up_to_date(main, &heads)?;
        for n in fit {
            let (head, reports) = (&sources[n].head, &sources[n].reports);
            if !current.contains(head.as_str())
                || !self.whole(own, rules, reports, &*self.flows(head)?)
            {
                continue;
            }
            let Some(flight) = self.build(main, &[(*n, head.clone())], sources, now)? else {
                continue;
            };
            if self.tree(&flight.tip)? == self.tree(head)? {
                println!(
                    "#{n} already holds the tip of {}, so its own check tested what lands.",
                    self.src.branch
                );
                return Ok(Some(flight));
            }
        }
        Ok(None)
    }
    /// One batch of `members` on `base`, without those that cannot be merged into it.
    fn build(
        &self,
        base: &str,
        members: &[Member],
        sources: &SourceMap,
        now: &str,
    ) -> Result<Option<Flight>> {
        let rows: Vec<_> = members
            .iter()
            .map(|(n, h)| {
                object([
                    ("number", (*n).into()),
                    ("head", h.as_str().into()),
                    ("author", sources[n].author.as_str().into()),
                ])
            })
            .collect();
        let aside = |_: &Value| "it cannot be merged on top of what is ahead of it.".to_owned();
        let made = self.combine(base, &rows, aside)?;
        Ok(made.map(|(tip, aboard)| Flight {
            group: Group::of(aboard),
            base: base.to_owned(),
            tip,
            started: now.to_owned(),
            asked: now.to_owned(),
            ..Flight::default()
        }))
    }
    /// The next flight, with those of `members` that can land on top of the others. One that not even
    /// the branch by itself takes is held.
    fn fly(
        &self,
        own: &Own,
        main: &str,
        train: &mut Train,
        members: &[Member],
        sources: &SourceMap,
        now: &str,
    ) -> Result<Option<Flight>> {
        let branch = self.src.branch;
        let base = train.flights.last().map_or(main, |f| &f.tip).to_owned();
        let mut left = members.to_vec();
        let mut held = BTreeMap::new();
        let flight = loop {
            let Some(flight) = self.build(&base, &left, sources, now)? else {
                break None;
            };
            if own.land == Land::Push {
                break Some(flight);
            }
            let mut all = train.flights.clone();
            let ahead: usize = all.iter().map(|f| f.group.members.len()).sum();
            all.push(flight.clone());
            let misfit = self.misfit(own, main, &self.steps(&all)?)?;
            let Some(i) = misfit.filter(|i| *i >= ahead) else {
                break Some(flight);
            };
            let (n, head) = flight.group.members[i - ahead].clone();
            if i == 0 {
                held.insert(n, format!("GitHub merges it into {branch} in another way than lit does, so lit cannot test what would land. Bring it up to date with {branch}"));
            } else {
                println!("Hold #{n}: GitHub cannot merge it right after what is ahead of it. It has its turn once that has landed.");
            }
            left.retain(|m| *m != (n, head.clone()));
        };
        let aboard = flight.as_ref().map_or(&[][..], |f| &f.group.members);
        for (n, head) in members.iter().filter(|m| !aboard.contains(m)) {
            if base == main {
                let args = ["merge-tree", "--write-tree", main, head];
                if !self.repo.output(&args, None)?.status.success() {
                    held.insert(*n, conflict(branch));
                }
            }
            if let Some(why) = held.remove(n) {
                let held = Held {
                    head: head.clone(),
                    why,
                    at: now.to_owned(),
                    ..Held::default()
                };
                train.held.insert(*n, held);
            }
        }
        Ok(flight)
    }
    /// The branch as it is, as a commit of its own that can be tested. A workflow can leave out jobs
    /// for which nothing changed since the commit before: that is `since`.
    fn control(&self, main: &str, since: &str, now: &str) -> Result<Flight> {
        let tree = self.tree(main)?;
        let said = format!("Test {} by itself\n\n{now}", self.src.branch);
        let mut args = vec!["-c", "user.name=lit", "-c", "user.email=batch@localhost"];
        args.extend(["commit-tree", &tree, "-p", since, "-m", &said]);
        Ok(Flight {
            base: main.to_owned(),
            tip: self.repo.text(&args, None)?,
            started: now.to_owned(),
            asked: now.to_owned(),
            asks: 1,
            ..Flight::default()
        })
    }
    /// The newest commit on the branch behind all that nobody has tested there, and behind where those
    /// left it that this can be about.
    fn behind(&self, main: &str, train: &Train) -> Result<String> {
        let flights = train.flights.iter().map(|f| &f.group);
        let aboard = train.suspects.iter().chain(flights);
        let heads = aboard.flat_map(|g| &g.members).map(|(_, head)| head);
        let proof = train.proven.iter().map(|p| &p.commit);
        let before = train.broken.iter().map(|b| &b.since);
        let points = heads.chain(proof).chain(before).filter(|c| guard::oid(c));
        let points: Vec<_> = points.map(String::as_str).collect();
        self.fetch(points.iter().copied())?;
        let mut args = vec!["merge-base", "--octopus", main];
        args.extend(points);
        // Someone can have replaced what the branch held.
        let found = self.repo.text(&args, None).ok();
        Ok(found.filter(|c| guard::oid(c)).unwrap_or(main.to_owned()))
    }
    /// Adds the next flight to the train, or the test of the branch by itself, if there is
    /// something to fly and room for it. Its tip.
    fn cut(
        &self,
        own: &Own,
        main: &str,
        train: &mut Train,
        labelled: &[u64],
        sources: &SourceMap,
        now: &str,
    ) -> Result<Option<String>> {
        let settled = |b: &Broken| b.reds >= REDS && since(&b.at, now) < b.stands();
        let doubt = train.doubt || train.suspects.iter().any(Group::grounded);
        if doubt && !train.broken.as_ref().is_some_and(settled) && train.control.is_none() {
            let flight = self.control(main, &self.behind(main, train)?, now)?;
            let tip = flight.tip.clone();
            println!("Batch {} is {} by itself.", short(&tip), self.src.branch);
            train.control = Some(flight);
            return Ok(Some(tip));
        }
        let last = train.flights.last().map(|f| f.suspect);
        let ahead = train.flights.len();
        let room = match own.behind {
            _ if train.broken.is_some() => ahead == 0,
            Some(behind) => ahead <= behind,
            None if last == Some(true) => ahead <= BEHIND_SUSPECTS,
            None => ahead <= BEHIND && chance(&train.flights, &train.red)? <= RED_LIMIT,
        };
        if !room {
            return Ok(None);
        }
        let known = train.known();
        let fresh = |want: fn(&Source) -> bool| -> Vec<u64> {
            let new = labelled.iter().filter(|n| !known.contains(n));
            new.filter(|n| want(&sources[n])).copied().collect()
        };
        let mut ready = fresh(Source::ready);
        let mut early = match own.early {
            true => fresh(|s| matches!(s.standing, Standing::Waiting | Standing::Silent(_))),
            false => vec![],
        };
        early.retain(|n| train.left.get(n).is_none_or(|times| *times < LEAVES));
        let late = |n: &u64| matches!(sources[n].lags, Some((_, Lag::Hangs | Lag::Late)));
        early.retain(|n| !late(n) && train.too_soon(&sources[n].theirs, now).is_none());
        if let ([n], true, None) = (early.as_slice(), ready.is_empty(), last) {
            // Its own check is already testing what would land.
            let head = sources[n].head.as_str();
            if !self.up_to_date(main, &[head])?.is_empty() {
                early.clear();
            }
        }
        let limit = split::limit(self.limit, Some(&train.red))?.unwrap_or(usize::MAX);
        let waiting = ready.len() + early.len();
        // Those that cannot be merged into this batch are not tried again for it.
        let take = |from: &mut Vec<u64>| {
            let some = from.drain(..limit.min(from.len()));
            Group::of(some.map(|n| (n, sources[&n].head.clone())).collect())
        };
        loop {
            let suspect = train.suspects.iter().position(|g| !g.grounded());
            let some = (!ready.is_empty(), !early.is_empty());
            let Some(next) = boarding(last, suspect, train.fresh_next, some.0, some.1) else {
                return Ok(None);
            };
            let (group, kind) = match next {
                Boarding::Suspect(i) => (train.suspects.remove(i), "again"),
                Boarding::Fresh => (take(&mut ready), "ready"),
                Boarding::Early => (take(&mut early), "while their own checks run"),
            };
            let made = self.fly(own, main, train, &group.members, sources, now)?;
            let Some(mut flight) = made else {
                continue;
            };
            flight.suspect = matches!(next, Boarding::Suspect(_));
            flight.asks = 1;
            if flight.group.members == group.members {
                flight.group = group;
            }
            train.fresh_next = flight.suspect;
            let of = match flight.suspect {
                true => String::new(),
                false => format!(" of {waiting} waiting"),
            };
            let behind = train.flights.last().map_or(String::new(), |f| {
                format!(", behind batch {}", short(&f.tip))
            });
            println!(
                "Batch {} takes {}{of} PRs, {kind}: {}{behind}.",
                short(&flight.tip),
                flight.group.members.len(),
                list(&flight.group.members)
            );
            let tip = flight.tip.clone();
            train.flights.push(flight);
            return Ok(Some(tip));
        }
    }
    /// Stores the train with its new flight and has that one tested.
    fn launch(
        &self,
        own: &Own,
        lock: &str,
        main: &str,
        mut train: Train,
        tip: &str,
        now: &str,
    ) -> Result<Next> {
        let mut tip = tip.to_owned();
        loop {
            let mut all = train.flights.iter().chain(&train.control);
            let flight = all.find(|f| f.tip == tip).unwrap().clone();
            let name = format!("refs/heads/{}", flight.branch(own, self.src.branch));
            let edits = vec![(name, String::new(), tip.clone())];
            let refused = match self.save(lock, main, &train, edits) {
                Ok(_) => {
                    self.ask(own, &flight)?;
                    return Ok(Next::Again);
                }
                Err(Error::Operation(e)) if e.contains(WITHHELD) => e,
                Err(e) => return Err(e),
            };
            if !flight.group.members.is_empty() {
                return self.unpushable(own, lock, main, train, refused, now);
            }
            // This is the branch by itself. What others changed in its workflows since the commit that
            // it is compared with counts as a change of lit's, so take one after that.
            let args = ["log", "-1", "--format=%H", main, "--", WORKFLOWS];
            let since = self.repo.text(&args, None)?;
            let args = ["rev-parse", &format!("{tip}^")];
            if since.is_empty() || self.repo.text(&args, None)? == since {
                return Err(Error::Operation(refused));
            }
            let again = self.control(main, &since, now)?;
            tip = again.tip.clone();
            train.control = Some(again);
        }
    }
    /// A token without the right to change workflows cannot even push a branch that does. Then those
    /// that change one wait for someone to merge them by hand, and the others fly again.
    fn unpushable(
        &self,
        own: &Own,
        lock: &str,
        main: &str,
        mut train: Train,
        refused: String,
        now: &str,
    ) -> Result<Next> {
        let mut first = None;
        for (k, flight) in train.flights.iter().enumerate() {
            for (n, head) in &flight.group.members {
                let changes = format!("{main}...{head}");
                let files = ["diff", "--name-only", &changes, "--", WORKFLOWS];
                if self.repo.text(&files, None)?.is_empty() {
                    continue;
                }
                first.get_or_insert(k);
                let held = Held {
                    head: head.clone(),
                    why: BY_HAND.into(),
                    at: now.to_owned(),
                    ..Held::default()
                };
                train.held.insert(*n, held);
            }
        }
        let Some(first) = first else {
            return Err(Error::Operation(refused));
        };
        let down = train.ground(first, own, self.src.branch, now);
        train.requeue(down);
        self.save(lock, main, &train, vec![])?;
        Ok(Next::Again)
    }
    /// Pushes the branch of a flight again if someone deleted it: nothing starts without it.
    fn revive(&self, own: &Own, flight: &Flight) -> Result<()> {
        let name = format!("refs/heads/{}", flight.branch(own, self.src.branch));
        let args = ["ls-remote", "--heads", &self.url, &name];
        if self.repo.text(&args, None)?.is_empty() {
            println!(
                "The branch of batch {} is gone. Pushing it again.",
                short(&flight.tip)
            );
            self.push(vec![(name, String::new(), flight.tip.clone())])?;
        }
        Ok(())
    }
    /// Has the test of a flight start: the workflow on its branch, or a pull request for it.
    fn ask(&self, own: &Own, flight: &Flight) -> Result<()> {
        let branch = flight.branch(own, self.src.branch);
        match &own.dispatch {
            Some(workflow) => self.dispatch(workflow, &branch),
            None => patiently(|| self.propose(&branch, flight)),
        }
        .map_err(Error::Hold)
    }
    fn propose(&self, branch: &str, flight: &Flight) -> std::result::Result<(), String> {
        let (client, repo) = (self.src.client, self.src.repository);
        let target = self.src.branch;
        let known = crate::propose::prior(client, repo, target, branch)?;
        if let Some(pr) = known.iter().find(|p| string(p, "state") == Some("OPEN")) {
            if flight.asks > 1 {
                // Its checks never started. Opened again, GitHub sends that event once more.
                let path = format!("repos/{repo}/pulls/{}", count(pr, "number"));
                for state in ["closed", "open"] {
                    client.patch(&path, object([("state", state.into())]))?;
                }
            }
            return Ok(());
        }
        let members = &flight.group.members;
        let mut title = format!("lit batch for {}", list(members));
        title.truncate(200);
        if members.is_empty() {
            title = format!("lit tests {target} by itself");
        }
        let lines = members
            .iter()
            .map(|(n, h)| format!("- #{n} at \x60{h}\x60\n"))
            .collect::<String>();
        let body = format!("lit tests exactly this result on `{target}` and lands it when it passes. Nothing is to be done here.\n\n{lines}");
        let url = crate::propose::create(client, repo, target, branch, &title, &body, false)?;
        println!("{url}");
        Ok(())
    }
    fn dispatch(&self, workflow: &str, branch: &str) -> std::result::Result<(), String> {
        let path = format!(
            "repos/{}/actions/workflows/{}/dispatches",
            self.src.repository,
            crate::propose::encode(workflow)
        );
        let ask = || {
            self.src
                .client
                .post(&path, object([("ref", branch.into())]))
        };
        match patiently(ask) {
            Ok(_) => Ok(()),
            Err(e) => Err(format!("Could not start `{workflow}` on {branch}: {e}")),
        }
    }

    /// Stops the runs of batches that were dropped and deletes the branches of all that are over,
    /// which also closes the pull request of one that did not land.
    fn sweep(&self, refs: &Refs, own: &Own, train: &mut Train, now: &str) {
        let (client, repo) = (self.src.client, self.src.repository);
        let mut stays = !train.stay.is_empty() && since(&train.stay, now) < 0;
        // Those that no record names any more, too.
        let flights = train.flights.iter().chain(&train.control);
        let known: BTreeSet<_> = flights.map(|f| f.branch(own, self.src.branch)).collect();
        let lost = refs.iter().filter_map(|(name, tip)| {
            let branch = name.strip_prefix("refs/heads/").unwrap_or(name);
            let known = known.contains(branch) || train.sweep.contains_key(branch);
            let lost = branch.starts_with("lit/flight/") && for_a_batch(branch, self.src.branch);
            (lost && !known).then_some((branch, tip))
        });
        // One that may not be deleted turns up again and again.
        let lost: Vec<_> = lost.take(if stays { 0 } else { SWEEPS }).collect();
        for (branch, tip) in lost {
            let swept = Swept {
                tip: tip.clone(),
                due: now.to_owned(),
                dropped: true,
            };
            train.sweep.insert(branch.to_owned(), swept);
        }
        let mut refused = String::new();
        train.sweep.retain(|branch, swept| {
            if since(&swept.due, now) < 0 {
                return true;
            }
            if std::mem::take(&mut swept.dropped) {
                let path = format!(
                    "repos/{repo}/actions/runs?head_sha={}&per_page=50",
                    swept.tip
                );
                let found = client.get(&path).unwrap_or(Value::Null);
                let runs = found.get("workflow_runs").and_then(|r| r.array().ok());
                for run in runs.unwrap_or_default() {
                    let id = count(run, "id");
                    if string(run, "status") != Some("completed")
                        && string(run, "head_branch") == Some(branch)
                        && Some(id) != self.here.run
                    {
                        let path = format!("repos/{repo}/actions/runs/{id}/cancel");
                        let _ = client.post(&path, Value::Object(Map::new()));
                    }
                }
            }
            if stays {
                return true;
            }
            match self.delete_branch(branch) {
                Ok(()) => false,
                Err(e) if passing(&e) => true,
                Err(e) => {
                    refused = format!("Could not delete the branch {branch}: {e}. lit tries again in an hour. Exclude `refs/heads/lit/**/*` from the rule that forbids it.");
                    stays = true;
                    true
                }
            }
        });
        if !refused.is_empty() {
            println!("{refused}");
            train.stay = later(now, RECHECK).unwrap_or_default();
        } else if !stays {
            train.stay.clear();
        }
        // What is left out here is found again by its name.
        while train.sweep.len() > SWEEPS {
            train.sweep.pop_first();
        }
    }
    /// Cancels the run at `link`, if GitHub lets lit do that.
    fn cancel(&self, link: &str) -> bool {
        let Some(id) = guard::run_id(self.src.repository, link) else {
            return false;
        };
        let path = format!("repos/{}/actions/runs/{id}/cancel", self.src.repository);
        let done = self.src.client.post(&path, Value::Object(Map::new()));
        done.is_ok()
    }
    /// Starts the workflows that a landing by GITHUB_TOKEN does not start by itself. One that does
    /// not start stays owed.
    fn start_owed(&self, train: &mut Train, stuck: &mut Option<String>) {
        let branch = self.src.branch;
        train.owed.retain(|workflow| {
            let sent = self.dispatch(workflow, branch);
            match &sent {
                Ok(()) => println!("Started `{workflow}` on {branch}."),
                Err(e) => *stuck = Some(e.clone()),
            }
            sent.is_err()
        });
    }
    /// What there is to write on pull requests.
    fn news(
        &self,
        train: &Train,
        label: &str,
        labelled: &[u64],
        found: &guard::Pulled,
        sources: &SourceMap,
    ) -> Vec<(u64, News)> {
        let branch = self.src.branch;
        let notes = train.held.iter().filter(|(_, h)| !h.note.is_empty());
        let mut news: Vec<_> = notes.map(|(n, _)| (*n, News::Returned)).collect();
        for n in train.notes.keys().filter(|n| !labelled.contains(n)) {
            let pr = &found[n].0;
            let why = match string(pr, "state") {
                Some("MERGED") => LANDED.to_owned(),
                Some("CLOSED") => "it was closed".to_owned(),
                _ if string(pr, "baseRefName") != Some(branch) => {
                    format!("it is not for {branch} any more")
                }
                _ if !labels(pr, label) => format!("its `{label}` label was taken off"),
                _ => continue, // GitHub's list is behind
            };
            news.push((*n, News::Left(why)));
        }
        let broken = train.broken.as_ref().is_some_and(|b| b.reds >= REDS);
        let grounded = if broken { train.grounded() } else { vec![] };
        let waits = format!("`{branch}` does not pass its test by itself, so nothing can land on it. This pull request has its turn once `{branch}` is repaired. If it is the repair, or what was wrong is over, take its label off and put it on again, and lit tests it next, alone");
        for n in labelled {
            let before = train.notes.get(n);
            let landed = |(m, head): &Member| m == n && *head == sources[n].head;
            let why = match &sources[n].standing {
                // GitHub's page says this one, or a comment of its own did. That is no reason for
                // another, but one that is there stays true.
                Standing::Out(_, false) if before.is_none() || train.landed.iter().any(landed) => {
                    continue
                }
                Standing::Out(why, _) => why.as_str(),
                _ if grounded.iter().any(|(m, _)| m == n) => waits.as_str(),
                _ => "",
            };
            if before.map_or("", |(_, said)| said) != why {
                news.push((*n, News::Held(why.to_owned())));
            }
        }
        news
    }
    /// Writes the `news`. A comment that cannot be posted never stops the queue.
    fn tell(&self, train: &mut Train, news: Vec<(u64, News)>, label: &str) {
        let client = self.src.client;
        for (n, what) in news {
            let issue = format!("repos/{}/issues/{n}", self.src.repository);
            if let News::Returned = what {
                let Some(held) = train.held.get_mut(&n) else {
                    continue;
                };
                let labels = object([("labels", Value::Array(vec![RETURNED.into()]))]);
                // The answer to the comment can have been lost.
                let sent = client
                    .post(&format!("{issue}/labels"), labels)
                    .and_then(
                        |_| match self.own_comment(n, |body| body == held.note.trim_end()) {
                            Some(_) => Ok(Value::Null),
                            None => {
                                let body = object([("body", held.note.as_str().into())]);
                                client.post(&format!("{issue}/comments"), body)
                            }
                        },
                    );
                match sent {
                    Ok(_) => {
                        println!("Returned #{n} to its author with the {RETURNED} label.");
                        held.note.clear();
                    }
                    Err(e) => println!("Could not write to #{n} yet: {e}"),
                }
                continue;
            }
            let (mut id, _) = train.notes.get(&n).cloned().unwrap_or_default();
            if id == 0 {
                let ours = |body: &str| [HELD, FREED, DONE].iter().any(|s| body.starts_with(s));
                id = self.own_comment(n, ours).unwrap_or(0);
            }
            let back = matches!(&what, News::Left(why) if why != LANDED);
            let (said, why) = match what {
                News::Left(why) => (format!("{DONE}: {why}.\n"), None),
                News::Held(why) if !why.is_empty() => (format!("{HELD}: {why}.\n\nIt still carries the `{label}` label, so lit looks again on each of its passes and changes this comment then. To have it look at once, take the label off and put it on again.\n"), Some(why)),
                _ => (format!("{FREED}.\n"), Some(String::new())),
            };
            if why.is_none() && id == 0 {
                train.notes.remove(&n); // there is nothing that could be out of date
                continue;
            }
            let body = object([("body", said.as_str().into())]);
            let sent = if id == 0 {
                client.post(&format!("{issue}/comments"), body)
            } else {
                let path = format!("repos/{}/issues/comments/{id}", self.src.repository);
                client.patch(&path, body)
            };
            match sent {
                Ok(comment) => {
                    let id = if id == 0 { count(&comment, "id") } else { id };
                    match why {
                        Some(why) => train.notes.insert(n, (id, why)),
                        None => train.notes.remove(&n),
                    };
                    if back {
                        train.ended.insert(n, id);
                    }
                    while train.ended.len() > NAMES {
                        train.ended.pop_first();
                    }
                }
                Err(e) => {
                    println!("Could not write to #{n}: {e}");
                    // Someone deleted it, or it is the last word on a page where lit may not write.
                    if e.starts_with("GitHub 404") || why.is_none() && !passing(&e) {
                        train.notes.remove(&n);
                    }
                }
            }
        }
    }
    /// The comment of lit's own on `n` that is what `ours` says of its text. A record can get lost.
    fn own_comment(&self, n: u64, ours: impl Fn(&str) -> bool) -> Option<u64> {
        let q = "query($o:String!,$r:String!,$n:Int!){repository(owner:$o,name:$r){pullRequest(number:$n){comments(last:100){nodes{databaseId body viewerDidAuthor}}}}}";
        let found = self.src.query(q, self.src.vars(n)).ok()?;
        let comments = found
            .get("repository")?
            .get("pullRequest")?
            .get("comments")?;
        let mut comments = comments.get("nodes")?.array().ok()?.iter().rev();
        let own = comments.find(|c| {
            flag(c, "viewerDidAuthor") && string(c, "body").is_some_and(|b| ours(b.trim_end()))
        })?;
        Some(count(own, "databaseId"))
    }
    fn board_lines(
        &self,
        own: &Own,
        train: &Train,
        seen: &[Seen],
        labelled: &[u64],
        sources: &SourceMap,
        now: &str,
    ) {
        for n in labelled {
            if let Standing::Out(why, _) = &sources[n].standing {
                println!("Hold #{n}: {why}.");
            }
        }
        let known = train.known();
        let waits = |n: &&u64| own.early && sources[n].out().is_none() && !known.contains(n);
        for n in labelled.iter().filter(waits) {
            if let Some((name, usual)) = train.too_soon(&sources[n].theirs, now) {
                let (usual, took) = (usual / 60, train.took / 60);
                println!("#{n} boards later: `{}` takes about {usual} minutes, and the test of a batch {took}.", clean(name));
            }
        }
        for (i, (f, s)) in train.flights.iter().zip(seen).enumerate() {
            let state = match &s.verdict {
                Verdict::Unseen => "waiting for its test to start".to_owned(),
                Verdict::Running => match &s.awaits {
                    Some(name) => format!("waiting for someone else to report `{name}`"),
                    None => format!("testing for {}s", since(&f.asked, now).max(0)),
                },
                Verdict::Green => {
                    let open = f
                        .group
                        .members
                        .iter()
                        .filter(|(n, _)| !sources[n].cleared());
                    match open.cloned().collect::<Vec<_>>() {
                        open if open.is_empty() => "passed; waiting for what flies ahead".into(),
                        open => format!("passed; waiting for the own checks of {}", list(&open)),
                    }
                }
                // Whose fault it is these may show by themselves.
                Verdict::Red if i == 0 => {
                    let waits = |m: &&Member| sources[&m.0].tells;
                    let own: Vec<_> = f.group.members.iter().filter(waits).cloned().collect();
                    format!("failed; waiting for the own checks of {}", list(&own))
                }
                Verdict::Red => "failed; waiting for what flies ahead".into(),
                Verdict::Void(why) => why.clone(),
                Verdict::Short(job) => format!("passed without `{job}`"),
            };
            println!(
                "Batch {} ({} of {}) with {}: {state}.",
                short(&f.tip),
                i + 1,
                train.flights.len(),
                list(&f.group.members)
            );
        }
        if train.flights.is_empty() {
            let grounded = train.grounded();
            let waits =
                |n: &&u64| sources[n].out().is_none() && !grounded.iter().any(|(m, _)| m == *n);
            let waits = labelled.iter().filter(waits).map(|n| format!("#{n}"));
            match waits.collect::<Vec<_>>().as_slice() {
                [] if grounded.is_empty() => println!("Nothing to land on {}.", self.src.branch),
                [] => {}
                some => println!("Waiting for the checks of {}.", some.join(", ")),
            }
        }
    }
}
/// Why a pull request that conflicts with `branch` does not land.
fn conflict(branch: &str) -> String {
    format!("it conflicts with {branch}. Merge {branch} into it, or rebase it")
}
/// Why `target` did not take a push, as Git tells it: in the `report` of each branch, or in what else
/// it `said`. None if the push failed for another reason.
fn declined(report: &str, said: &str, target: &str) -> Option<String> {
    let rows = report.lines().filter(|l| l.starts_with('!'));
    let rows: Vec<_> = rows.filter(|l| l.contains("[remote rejected]")).collect();
    // Of several branches in one push GitHub can name this reason at any.
    let reason = |row: &&str| {
        row.split_once("[remote rejected] (")
            .map(|(_, r)| r.to_owned())
    };
    let withheld = rows
        .iter()
        .filter_map(reason)
        .find(|r| r.contains(WITHHELD));
    let row = rows.iter().find(|l| l.contains(target))?;
    let own = || reason(row).filter(|_| !said.lines().any(|l| l.starts_with("remote:")));
    let why = withheld
        .or_else(own)
        .map(|r| r.trim_end_matches(')').to_owned());
    Some(why.unwrap_or_else(|| direct::refusal(said)))
}
/// Whether the failure of a request says nothing about what was asked.
fn passing(error: &str) -> bool {
    !error.starts_with("GitHub 4") || error.contains("rate limit")
}
/// Asks GitHub for something up to three times. None of what is asked this way does harm twice.
fn patiently<T>(
    ask: impl Fn() -> std::result::Result<T, String>,
) -> std::result::Result<T, String> {
    let mut wait = 1;
    loop {
        match ask() {
            Err(_) if wait < 4 => pause(wait),
            answer => return answer,
        }
        wait *= 2;
    }
}

fn no_room(why: &str) -> Error {
    hold(format!("{why}\nThis repository has a branch called `lit`. Next to it Git cannot have `lit/...`, where lit keeps its records. Rename or delete that branch."))
}
/// Whether lit made the branch `name` for a batch on `target`.
fn for_a_batch(name: &str, target: &str) -> bool {
    let pull = name.strip_prefix(guard::PREFIX);
    pull.and_then(|s| s.split_once('/'))
        .is_some_and(|(base, tip)| guard::oid(base) && guard::oid(tip))
        || name
            .strip_prefix(&format!("lit/flight/{target}/"))
            .is_some_and(guard::oid)
}
/// Whether `label` was put on a pull request (`LabeledEvent`) or taken off (`UnlabeledEvent`) after `then`.
fn labelled_since(pr: &Value, event: &str, label: &str, then: &str) -> bool {
    let events = pr
        .get("labelings")
        .and_then(|t| t.get("nodes")?.array().ok());
    let its = |e: &&Value| {
        let name = e.get("label").and_then(|l| string(l, "name"));
        string(e, "__typename") == Some(event)
            && name.is_some_and(|n| n.eq_ignore_ascii_case(label))
    };
    let last = events.unwrap_or_default().iter().rfind(its);
    let at = last.and_then(|e| string(e, "createdAt"));
    at.is_some_and(|at| since(then, at) > 0)
}
/// The commit at the head of a pull request as read.
fn newest_commit(pr: &Value) -> Option<&Value> {
    let commits = pr.get("commits")?.get("nodes")?.array().ok()?;
    let commit = commits.last()?.get("commit")?;
    (string(commit, "oid") == string(pr, "headRefOid")).then_some(commit)
}
/// Seconds that the test of a flight took which passed.
fn took(flight: &Flight, seen: &Seen, now: &str) -> u64 {
    let end = string(&seen.row, "createdAt").unwrap_or(now);
    since(&flight.asked, end).clamp(0, PATIENCE as i64) as u64
}
/// Whether a pull request as read carries `label`; GitHub does not tell upper case from lower.
fn labels(pr: &Value, label: &str) -> bool {
    pr.get("labels")
        .and_then(|l| l.get("nodes")?.array().ok())
        .is_some_and(|nodes| {
            nodes
                .iter()
                .any(|l| string(l, "name").is_some_and(|n| n.eq_ignore_ascii_case(label)))
        })
}
/// Text from elsewhere, short and safe to put in a comment.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && *c != '`')
        .take(200)
        .collect()
}
/// The comment that sends a pull request back to its author.
fn sent_back(branch: &str, base: &str, head: &str, row: &Value, tests: &[String]) -> String {
    let check = string(row, "context").filter(|c| !c.is_empty()).map(clean);
    let link = string(row, "targetUrl").filter(|l| !l.is_empty());
    let mut lines = vec![
        format!("- `{branch}` at the time: `{base}`"),
        format!("- This pull request's head: `{head}`"),
    ];
    match (check, link) {
        (Some(c), Some(l)) => lines.push(format!("- Failed check: `{c}` ([run]({l}))")),
        (None, Some(l)) => lines.push(format!("- [The run that failed]({l})")),
        (Some(c), None) => lines.push(format!("- Failed check: `{c}`")),
        (None, None) => {}
    }
    if !tests.is_empty() {
        let mut named: Vec<_> = tests.iter().take(10).map(|t| format!("`{t}`")).collect();
        if tests.len() > 10 {
            named.push(format!("{} more", tests.len() - 10));
        }
        lines.push(format!("- Failing tests: {}", named.join(", ")));
    }
    format!(
        "lit sent this pull request back: merged into `{branch}` with nothing else, its test failed. So did an earlier test with it aboard, which makes chance unlikely.\n\n{}\n\nPush a fix to this branch and lit takes it again. If you think the test is at fault, take off the `{RETURNED}` label to have this same commit tried once more.\n",
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn member(n: u64) -> Member {
        (n, format!("{n:040x}"))
    }
    fn flight(numbers: &[u64], suspect: bool) -> Flight {
        Flight {
            group: Group::of(numbers.iter().map(|n| member(*n)).collect()),
            base: "a".repeat(40),
            tip: format!("{:040x}", 0xf00 + numbers[0]),
            started: "2023-11-14T22:13:20+00:00".into(),
            asked: "2023-11-14T22:13:20+00:00".into(),
            asks: 1,
            suspect,
        }
    }
    fn names(of: &[&str]) -> Names {
        of.iter().map(|n| (*n).to_owned()).collect()
    }
    #[test]
    fn what_the_branch_passes_is_known_job_by_job() {
        let at = "2023-11-14T22:13:20+00:00";
        let proof = |tree: &str, jobs: &[&str]| Proof {
            commit: format!("commit of {tree}"),
            tree: tree.into(),
            at: at.into(),
            jobs: names(jobs),
        };
        let mut train = Train::default();
        let sure = |t: &Train, tree: &str, failed: &[&str]| t.sure(tree, &names(failed), at);
        assert!(!sure(&train, "a", &[]));
        train.prove(proof("a", &["ci/test", "ci/docs"]), "");
        assert!(sure(&train, "a", &["ci/test"]) && sure(&train, "a", &[]));
        assert!(!sure(&train, "a", &["ci/e2e"]) && !sure(&train, "b", &["ci/test"]));
        // `docs` can have passed because it had nothing to collect from the other one.
        assert!(!sure(&train, "a", &["ci/docs", "ci/e2e"]));
        assert!(!train.sure("a", &names(&["ci/test"]), "2023-11-14T23:13:20+00:00"));
        // A batch that had no work for `test` leaves it as it was.
        train.prove(proof("b", &["ci/docs"]), "a");
        assert!(sure(&train, "b", &["ci/test"]));
        // Somebody pushed `c`. The next batch says nothing about what that did to `test`.
        train.prove(proof("d", &["ci/docs"]), "c");
        assert!(!sure(&train, "d", &[]) && sure(&train, "b", &["ci/test"]));
        train.prove(proof("e", &["ci/docs", "ci/test"]), "d");
        assert!(sure(&train, "e", &["ci/test"]));
        // It fails `test` by itself, which says nothing against `docs`.
        train.broken = Some(Broken {
            at: at.into(),
            fails: names(&["ci/test"]),
            passes: names(&["ci/docs"]),
            ..Broken::default()
        });
        assert!(sure(&train, "e", &["ci/docs"]) && sure(&train, "e", &["ci/docs", "ci/test"]));
        for failed in [&["ci/test"][..], &["ci/e2e"], &[]] {
            assert!(!sure(&train, "e", failed), "{failed:?}");
        }
    }
    #[test]
    fn a_record_reads_back_as_it_was_written() {
        let mut train = Train {
            flights: vec![flight(&[1, 2], false), flight(&[3], true)],
            suspects: vec![Group {
                members: vec![member(4)],
                reds: 1,
                voids: 1,
                failed: names(&["ci.yml/test"]),
                accused: "a comment".into(),
                at: "2023-11-14T22:13:20+00:00".into(),
            }],
            control: Some(Flight {
                group: Group::default(),
                ..flight(&[9], false)
            }),
            doubt: true,
            broken: Some(Broken {
                commit: "b".repeat(40),
                first: "2023-11-14T21:13:20+00:00".into(),
                at: "2023-11-14T22:13:20+00:00".into(),
                reds: 2,
                fails: names(&["ci.yml/test"]),
                passes: names(&["ci.yml/lint"]),
                since: "b".repeat(40),
            }),
            jobs: [("ci.yml/test", 1100), ("status/full", 0)]
                .map(|(job, took)| (job.to_owned(), took))
                .into(),
            waits: [("visual".to_owned(), vec![2700, 0])].into(),
            moves: 2,
            proven: Some(Proof {
                commit: "a".repeat(40),
                tree: "f".repeat(40),
                at: "2023-11-14T22:13:20+00:00".into(),
                jobs: names(&["ci.yml/test"]),
            }),
            streak: 1,
            red: json::parse("[1.8,20.5]").unwrap(),
            took: 1200,
            over: "2023-11-14T22:13:20+00:00".into(),
            fresh_next: true,
            owed: vec!["deploy.yml".into()],
            home: Some(("lit".into(), "land".into())),
            stay: "2023-11-14T23:13:20+00:00".into(),
            landed: vec![member(5)],
            ..Train::default()
        };
        train.held.insert(
            6,
            Held {
                head: "c".repeat(40),
                why: "it failed".into(),
                at: "2023-11-14T22:13:20+00:00".into(),
                returned: true,
                note: "text\nwith \"lines\"".into(),
                setup: "a tree".into(),
                job: "lint".into(),
            },
        );
        train.notes.insert(7, (77, "a fork".into()));
        train.ended.insert(9, 99);
        train.left.insert(8, 2);
        let quiet = Quiet {
            head: "e".repeat(40),
            first: "2023-11-14T22:13:20+00:00".into(),
            since: String::new(),
        };
        train.quiet.insert(8, quiet);
        train.sweep.insert(
            "lit/flight/main/x".into(),
            Swept {
                tip: "d".repeat(40),
                due: "2023-11-14T22:13:20+00:00".into(),
                dropped: true,
            },
        );
        let read = Train::read(&json::parse(&json::canonical(&train.write())).unwrap()).unwrap();
        assert_eq!(read, train);
        assert_eq!(
            Train::read(&Train::default().write()).unwrap(),
            Train::default()
        );
        // The record of the queue that goes through GitHub's is not one of these.
        assert!(Train::read(&json::parse(r#"{"remaining":[]}"#).unwrap()).is_err());
    }
    #[test]
    fn the_furthest_green_flight_lands_what_flies_ahead_of_it() {
        use Verdict::{Green, Red, Running, Unseen};
        let of = |v: &[Verdict], ready: &[bool], covers: bool| {
            let verdicts: Vec<_> = v.iter().collect();
            landable(&verdicts, |i| ready[i], |_, _| covers)
        };
        let at = |v: &[Verdict], ready: &[bool]| of(v, ready, true);
        assert_eq!(at(&[], &[]), None);
        assert_eq!(at(&[Running, Unseen], &[true, true]), None);
        assert_eq!(at(&[Green, Running], &[true, true]), Some(0));
        // The one ahead still runs: the tree that lands is the one behind it, and that one passed.
        assert_eq!(at(&[Running, Green], &[true, true]), Some(1));
        assert_eq!(at(&[Green, Green, Running], &[true; 3]), Some(1));
        // Nothing lands over a failure, or with a pull request that is not ready.
        assert_eq!(at(&[Red, Green], &[true, true]), None);
        assert_eq!(at(&[Green, Green], &[false, true]), None);
        assert_eq!(at(&[Green, Green], &[true, false]), Some(0));
        let void = Verdict::Void("cancelled".into());
        assert_eq!(at(&[void, Green], &[true, true]), Some(1));
        // The test of one behind stands for another only if it had all that one needs.
        let short = Verdict::Short("docs".into());
        assert_eq!(of(&[Running, Green], &[true, true], false), None);
        assert_eq!(of(&[Green, Green], &[true, true], false), Some(1));
        assert_eq!(of(&[Green, Running, Green], &[true; 3], false), Some(0));
        assert_eq!(at(&[short.clone(), Green], &[true, true]), Some(1));
        assert_eq!(of(&[short, Green], &[true, true], false), None);
    }
    #[test]
    fn suspects_and_fresh_pull_requests_take_turns() {
        use Boarding::{Early, Fresh, Suspect};
        assert_eq!(boarding(None, None, false, false, false), None);
        assert_eq!(boarding(None, Some(0), false, true, true), Some(Suspect(0)));
        assert_eq!(boarding(None, Some(0), true, true, true), Some(Fresh));
        assert_eq!(boarding(None, Some(0), true, false, true), Some(Suspect(0)));
        // Those whose own check still runs fly only when nothing else can.
        assert_eq!(boarding(Some(false), None, true, false, true), Some(Early));
        // Behind a suspect only another suspect flies.
        assert_eq!(boarding(Some(true), None, true, true, true), None);
        let next = boarding(Some(true), Some(1), true, true, false);
        assert_eq!(next, Some(Suspect(1)));
    }
    #[test]
    fn another_flight_is_added_only_while_the_first_is_likely_to_pass() {
        let of = |f: &[Flight], red: &str| chance(f, &json::parse(red).unwrap()).unwrap();
        assert!(of(&[flight(&[1, 2, 3, 4], false)], "null") <= RED_LIMIT);
        assert!(of(&[flight(&[1, 2, 3, 4], false)], "[2,20]") > RED_LIMIT);
        assert!(of(&[flight(&[1], false)], "[2,20]") <= RED_LIMIT);
        assert!(of(&[flight(&[1], true)], "null") > RED_LIMIT);
    }
    fn own() -> Own {
        Own {
            land: Land::Push,
            dispatch: Some("lit.yml".into()),
            early: true,
            behind: None,
            after: vec![],
            pull_checks: vec!["title".into()],
        }
    }
    #[test]
    fn a_check_about_the_pull_request_goes_by_its_own_name() {
        let about = |check: &str| own().about_pull("ci.yml", check);
        for one in ["title", "title (18, linux)", "title / look"] {
            assert!(about(one), "{one}");
        }
        // A job of that name inside of another can test the code.
        for other in ["subtitle", "titles", "title-2", "title/x", "ci / title"] {
            assert!(!about(other), "{other}");
        }
        // One workflow's own says nothing about what the branch asks for.
        let pull_checks = vec!["title.yml/title".into()];
        let of_one = Own {
            pull_checks,
            ..own()
        };
        assert!(of_one.about_pull("title.yml", "title / look"));
        assert!(!of_one.about_pull("ci.yml", "title") && !of_one.about_pull("", "title"));
    }
    #[test]
    fn lit_keeps_in_mind_what_ran_for_a_batch() {
        let job = |name: &str, took: u64| judge::Done {
            file: "ci.yml".into(),
            name: name.into(),
            ran: took > 0,
            failed: false,
            took,
        };
        let (test, docs) = ("ci.yml/test".to_owned(), "ci.yml/docs".to_owned());
        let mut train = Train::default();
        train.learn(&vec![job("test", 1000), job("docs", 0)]);
        assert_eq!(train.jobs, Times::from([(test.clone(), 1000)]));
        // The longest time counts, and less so the longer ago that was.
        train.learn(&vec![job("test", 100), job("docs", 5)]);
        let both = Times::from([(test.clone(), 800), (docs.clone(), 5)]);
        assert_eq!(train.jobs, both);
        train.learn(&vec![job("test", 5000)]);
        assert_eq!(train.jobs[&test], 5000);
        // Each has a limit of its own, and one that lit never saw to the end as much as GitHub gives.
        let none = Times::new();
        assert_eq!(train.allows(&test, &none), 20_000);
        assert_eq!(train.allows(&docs, &none), 3600);
        assert_eq!(train.allows("ci.yml/e2e", &none), PATIENCE as i64);
        // A pull request can show that it takes longer.
        let others = Times::from([(docs.clone(), 1200), (test.clone(), 60)]);
        assert_eq!(train.allows(&docs, &others), 4800);
        assert_eq!(train.allows(&test, &others), 20_000);
        // Where nothing shows it, a limit that was too short doubles.
        train.slower(&[(docs.clone(), 3700)]);
        assert_eq!(train.allows(&docs, &none), 7400);
        train.learn(&(0..NAMES).map(|i| job(&format!("shard {i}"), 1)).collect());
        assert!(train.jobs.len() < NAMES);
    }
    #[test]
    fn grounding_a_flight_keeps_the_suspects_and_their_counts() {
        let own = own();
        let mut old = flight(&[3], true);
        old.group.reds = 1;
        let mut train = Train {
            flights: vec![flight(&[1], false), old.clone(), flight(&[2], false)],
            suspects: vec![Group::of(vec![member(8)])],
            ..Train::default()
        };
        let down = train.ground(1, &own, "main", "2023-11-14T22:13:20+00:00");
        train.requeue(down);
        assert_eq!(train.flights.len(), 1);
        assert_eq!(train.suspects, [old.group, Group::of(vec![member(8)])]);
        assert_eq!(train.sweep.len(), 2);
        assert_eq!(train.known(), BTreeSet::from([1, 3, 8]));
        assert!(train.sweep.values().all(|s| s.dropped));
    }
    #[test]
    fn a_move_of_the_branch_leaves_each_suspect_what_still_counts() {
        let group = |n: u64, reds: u64, voids: u64, accused: &str| Group {
            members: vec![member(n)],
            reds,
            voids,
            accused: accused.into(),
            ..Group::default()
        };
        let suspects = vec![
            group(1, 1, 0, ""),
            group(2, REDS, 0, "it failed"),
            group(3, 0, VOIDS, "it never ends"),
        ];
        let mut train = Train {
            suspects: suspects.clone(),
            ..Train::default()
        };
        train.forgive();
        let once_more = group(2, REDS - 1, 0, "");
        let left = [suspects[0].clone(), once_more, suspects[2].clone()];
        assert_eq!(train.suspects, left);
        // It was the branch that got no answer: those it held up are as good as new.
        train.suspects = suspects.clone();
        train.broken = Some(Broken::default());
        train.forgive();
        assert_eq!(train.suspects, suspects[..1]);
        assert!(train.broken.is_none());
        // Where it failed, that is so for all but the one whose test never ends.
        train.suspects = suspects.clone();
        train.broken = Some(Broken {
            fails: Names::from(["test".into()]),
            ..Broken::default()
        });
        train.forgive();
        assert_eq!(train.suspects, [suspects[0].clone(), suspects[2].clone()]);
    }
    #[test]
    fn a_record_can_only_have_the_branches_of_batches_deleted() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        assert!(for_a_batch(&batch_name(&a, &b), "main"));
        assert!(for_a_batch(&format!("lit/flight/main/{b}"), "main"));
        for other in [
            "main".to_owned(),
            "lit/flight/main/main".into(),
            format!("lit/flight/release/{b}"),
            format!("codex/ci/lit-v1/{a}"),
            format!("codex/ci/lit-v1/{a}/../../../../main"),
        ] {
            assert!(!for_a_batch(&other, "main"), "{other}");
        }
    }
    #[test]
    fn a_label_that_was_put_on_or_taken_off_again_shows_in_its_events() {
        let event = |kind: &str, at: &str, label: &str| {
            format!(
                r#"{{"__typename":"{kind}Event","createdAt":"2023-11-14T22:{at}:00Z","label":{{"name":"{label}"}}}}"#
            )
        };
        let all = [
            event("Labeled", "00", "lit-ready"),
            event("Unlabeled", "10", "Lit-Ready"),
            event("Labeled", "11", "lit-ready"),
            event("Labeled", "30", "docs"),
        ];
        let pr = format!(r#"{{"labelings":{{"nodes":[{}]}}}}"#, all.join(","));
        let pr = json::parse(&pr).unwrap();
        let since = |kind: &str, at: &str| {
            labelled_since(
                &pr,
                kind,
                "lit-ready",
                &format!("2023-11-14T22:{at}:00+00:00"),
            )
        };
        assert!(since("LabeledEvent", "05") && since("UnlabeledEvent", "05"));
        assert!(!since("LabeledEvent", "11") && !since("UnlabeledEvent", "10"));
        assert!(!labelled_since(
            &Value::Null,
            "LabeledEvent",
            "lit-ready",
            ""
        ));
    }
    #[test]
    fn a_check_is_late_only_after_a_test_that_was_asked_for_later() {
        let at = |minute: u64| format!("2023-11-14T22:{minute}:00+00:00");
        let mut train = Train {
            took: 1200,
            ..Train::default()
        };
        assert_eq!(train.bears(&at(20)), PATIENCE as i64);
        for (over, bears) in [(10, PATIENCE as i64), (20, PATIENCE as i64), (30, 4800)] {
            train.over = at(over);
            assert_eq!(train.bears(&at(20)), bears, "{over}");
        }
    }
    #[test]
    fn a_batch_waits_for_a_check_from_elsewhere_that_takes_much_longer() {
        let mut train = Train {
            took: 600,
            ..Train::default()
        };
        let now = "2023-11-14T23:00:00+00:00";
        let owed = |first: &str| Elsewhere {
            first: first.to_owned(),
            owed: vec!["scan".to_owned(), "visual".to_owned()],
            ..Elsewhere::default()
        };
        let mut heed = |minutes: &[u64]| {
            for minutes in minutes {
                train.heed(&Times::from([("visual".to_owned(), minutes * 60)]));
            }
            let read = json::parse(&json::canonical(&train.write())).unwrap();
            assert_eq!(Train::read(&read).unwrap(), train);
            let soon = |first: &str| {
                let theirs = owed(first);
                let (name, usual) = train.too_soon(&theirs, now)?;
                assert_eq!(name, "visual");
                Some(usual / 60)
            };
            [
                soon(""),
                soon("2023-11-14T22:31:00+00:00"),
                soon("2023-11-14T22:30:00+00:00"),
            ]
        };
        assert_eq!(heed(&[]), [None; 3]);
        assert_eq!(heed(&[45]), [Some(45), Some(45), None]);
        assert_eq!(heed(&[15]), [None; 3]);
        // One in five may be quicker, and the oldest is forgotten.
        assert_eq!(heed(&[60, 60, 60]), [Some(45), Some(45), None]);
        assert_eq!(heed(&[5, 60]), [Some(60); 3]);
        assert_eq!(heed(&[5]), [None; 3]);
        // Nothing says yet how long the test of a batch takes.
        assert_eq!(heed(&[60; 5]), [Some(60); 3]);
        train.took = 0;
        assert_eq!(train.too_soon(&owed(""), now), None);
    }
    #[test]
    fn why_the_branch_refused_a_push_is_found_wherever_git_says_it() {
        let main = "refs/heads/main";
        let row = |to: &str, why: &str| {
            format!("!\t{0}:{to}\t[remote rejected] ({why})\n", "a".repeat(40))
        };
        let rule = row(main, "push declined due to repository rule violations");
        let said = "remote: error: GH013: Repository rule violations found for refs/heads/main.\nerror: failed to push some refs to 'x'\n";
        let why = declined(&rule, said, main).unwrap();
        assert!(why.contains("GH013"), "{why}");
        // GitHub gives this reason behind the branch alone.
        let workflow = "refusing to allow a GitHub App to create or update workflow `.github/workflows/ci.yml` without `workflows` permission";
        let failed = "error: failed to push some refs to 'x'\n";
        assert_eq!(
            declined(&row(main, workflow), failed, main).unwrap(),
            workflow
        );
        let other =
            row(main, "atomic transaction failed") + &row("refs/heads/lit/train/main", workflow);
        assert_eq!(declined(&other, failed, main).unwrap(), workflow);
        // Somebody pushed to a pull request in between.
        let stale = "!\tx:refs/heads/topic\t[rejected] (stale info)\n";
        assert_eq!(declined(stale, failed, main), None);
    }
    #[test]
    fn a_note_names_the_check_and_the_tests_and_cannot_be_broken_out_of() {
        let row = json::parse(
            r#"{"context":"test / unit","targetUrl":"https://github.com/o/r/actions/runs/5"}"#,
        )
        .unwrap();
        let tests: Vec<_> = (0..12).map(|i| clean(&format!("t{i}`\n@all"))).collect();
        let note = sent_back("main", "base", "head", &row, &tests);
        assert!(note.contains("`test / unit` ([run](https://github.com/o/r/actions/runs/5))"));
        assert!(note.contains("`t0@all`") && note.contains("2 more") && !note.contains("t10@"));
        assert!(note.contains(RETURNED));
        assert_eq!(clean(&"x".repeat(500)).len(), 200);
    }
}
