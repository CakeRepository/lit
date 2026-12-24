//! Land a batch on the target branch itself, without the merge queue, when checks that already
//! ran cover it: either the batch PR passed the full-suite status at its exact tip on the current
//! target, or every member passed it at its exact head and no two of them, nor the commits that
//! reached the target since a member was tested, change the same file. Anything else goes
//! through the merge queue as before, and the record says why.
use super::*;
use crate::merge::path_changes;
use guard::{approved, pin};

enum DirectPush {
    Acknowledged,
    Observed,
    Refused(String),
}

/// Compare the complete advertisement for the edited refs, including deletions.
/// Keep duplicates and unexpected lines so neither can be mistaken for a match.
fn reconcile(
    edits: &[Edit],
    target: &str,
    report: &[u8],
    observed: &str,
    why: &str,
) -> Result<DirectPush> {
    let (_, old, new) = edits
        .iter()
        .find(|(r, _, _)| r == target)
        .ok_or(Error::UncertainPush)?;
    if old.is_empty() || old == new || new.is_empty() || !observed.ends_with('\n') {
        return Err(Error::UncertainPush);
    }
    let mut rows: Vec<_> = observed.lines().collect();
    rows.sort_unstable();
    let matches = |after: bool| {
        let mut expected = Vec::new();
        for (name, before, next) in edits {
            let oid = if after { next } else { before };
            if !oid.is_empty() {
                expected.push(format!("{oid}\t{name}"));
            }
        }
        expected.sort_unstable();
        rows == expected
    };
    if matches(true) {
        return Ok(DirectPush::Observed);
    }
    // The old refs alone could be a read before an in-flight update.
    let spec = format!("\t{new}:{target}\t");
    let rejected = format!("!{spec}[remote rejected]");
    let report = String::from_utf8_lossy(report);
    let mut results = report.lines().filter(|line| line.contains(&spec));
    if matches(false)
        && results.next().is_some_and(|l| l.starts_with(&rejected))
        && results.next().is_none()
    {
        return Ok(DirectPush::Refused(refusal(why)));
    }
    Err(Error::UncertainPush)
}

// Ask for queue state on the final wrapper lookup itself. The group can be
// assigned while we check a waiting source, without any local write or pause.
const GROUP_QUERY: &str = r#"query GroupGuard($owner:String!,$name:String!,$base:String!,$head:String!){
  repository(owner:$owner,name:$name){pullRequests(baseRefName:$base,headRefName:$head,
    states:[OPEN,CLOSED,MERGED],first:100){nodes{number headRefOid isCrossRepository
      isInMergeQueue mergeQueueEntry{headCommit{oid}}}}}}"#;

// The checks of one commit, and whether PR $n has to pass each of them.
const AIR_QUERY: &str = r#"query AirGuard($o:String!,$r:String!,$oid:GitObjectID!,$n:Int!,$after:String){
  repository(owner:$o,name:$r){object(oid:$oid){... on Commit{statusCheckRollup{
    contexts(first:100,after:$after){pageInfo{hasNextPage endCursor} nodes{
    ... on CheckRun{name isRequired(pullRequestNumber:$n) status conclusion startedAt completedAt
      detailsUrl checkSuite{workflowRun{workflow{name}}}}
    ... on StatusContext{context isRequired(pullRequestNumber:$n) state createdAt targetUrl}}}}}}}}"#;

/// A batch in flight that shows no check beginning or ending for this long is taken for stalled, and
/// is started over if no run for it is left either.
const STALLED: i64 = 3600;
/// Nothing on one of GitHub's own runners takes longer.
const LONGEST: i64 = 23_400;

/// What the checks of a commit show so far.
#[derive(Debug, Default)]
struct Air {
    /// When one of them last began or ended.
    moved: Option<String>,
    /// How many seconds the one took that took longest, of those that the commit cannot land without.
    longest: i64,
    /// One that GitHub lists on the commit itself is not over.
    open: bool,
    /// A run of this repository has to say more about one that the commit cannot land without: the
    /// status that it posted is pending, or its check ended with no answer.
    owed: bool,
    /// The failed ones, and whether the commit cannot land without them.
    red: BTreeMap<String, bool>,
    /// The runs that post the statuses which the commit cannot land without.
    runs: BTreeSet<u64>,
}
impl Air {
    /// Adds a check that is `state` now: its conclusion, or else its status. One that is queued has
    /// done nothing yet, and one that was skipped or cancelled did nothing that a retry repeats.
    fn add(&mut self, name: &str, state: &str, times: [Option<&str>; 2], needed: bool) {
        let state = state.to_ascii_uppercase();
        let red = matches!(state.as_str(), "FAILURE" | "ERROR" | "TIMED_OUT");
        if red {
            *self.red.entry(name.to_owned()).or_default() |= needed;
        }
        if red || matches!(state.as_str(), "IN_PROGRESS" | "SUCCESS") {
            for t in times.into_iter().flatten() {
                if self.moved.as_deref().is_none_or(|last| last < t) {
                    self.moved = Some(t.to_owned());
                }
            }
            if let [Some(start), Some(end)] = times.map(|t| t.filter(|_| needed)) {
                self.longest = self.longest.max(seconds(start, end).unwrap_or(0));
            }
        }
    }
}

/// How a check of a commit stands: its conclusion, or else its status.
fn stands(row: &Value) -> &str {
    let end = string(row, "conclusion").or_else(|| string(row, "state"));
    end.or_else(|| string(row, "status")).unwrap_or("")
}

/// The first of `rows` that failed although the branch requires it, by name, with the page of its
/// run.
fn lost(rows: &[Value]) -> Option<(String, Value)> {
    let mut lost = BTreeMap::new();
    for row in rows {
        let name = string(row, "context").or_else(|| string(row, "name"));
        let required = row.get("isRequired") == Some(&Value::Bool(true));
        if let Some(name) = name.filter(|_| required) {
            let url = string(row, "targetUrl").or_else(|| string(row, "detailsUrl"));
            let page = url.and_then(|u| u.split("/job/").next()).unwrap_or("");
            let red = matches!(stands(row), "FAILURE" | "ERROR" | "TIMED_OUT");
            let all = lost.entry(name).or_insert((true, page));
            all.0 &= red;
        }
    }
    let (name, (_, page)) = lost.into_iter().find(|(_, (red, _))| *red)?;
    Some((name.to_owned(), object([("targetUrl", page.into())])))
}

/// How many batches in a row were started over before this one because nothing happened to them.
pub(super) fn silences(row: &Value) -> u64 {
    let times = row.get("silent").and_then(|v| v.number().ok());
    times.unwrap_or(0)
}

/// Whether a PR that could land on its own may do so ahead of the batch in flight.
enum Gate {
    Open,
    /// This check of the batch has failed already.
    Red(String),
    /// What the batch is doing that is worth waiting for.
    Shut(String),
}

/// A member's number with the files it changed, the files the target changed since its base,
/// and the files where its head and the batch tip differ.
pub(super) type Footprint = (u64, Vec<String>, Vec<String>, Vec<String>);

/// Why a batch can't land directly, or None when its members' own checks cover it: each
/// member's `own` files must be changed neither by the target `branch` since that member's base
/// (`drift`) nor by another member, the batch tip must keep each of them as its member left it
/// (`differ` lists the files where the member head and the tip differ), and the tip may change
/// nothing else (`extra` lists what the tip changes on the base).
pub(super) fn overlap(branch: &str, members: &[Footprint], extra: &[String]) -> Option<String> {
    let mut seen = BTreeMap::new();
    for (n, own, drift, differ) in members {
        let drift: BTreeSet<_> = drift.iter().collect();
        let differ: BTreeSet<_> = differ.iter().collect();
        for p in own {
            if drift.contains(p) {
                return Some(format!("#{n} and {branch} both changed {p}"));
            }
            if let Some(o) = seen.insert(p, n) {
                return Some(format!("#{o} and #{n} both changed {p}"));
            }
            if differ.contains(p) {
                return Some(format!("the batch does not keep #{n}'s {p}"));
            }
        }
    }
    extra
        .iter()
        .find(|p| !seen.contains_key(p))
        .map(|p| format!("the batch changes {p} outside its PRs"))
}

/// The most batch time a lone PR may throw away by landing first, in PR-seconds: the seconds the
/// batch has flown times the other PRs aboard it.
const OVERTAKE_LOSS: i64 = 1200;

impl Intake<'_> {
    /// A lost reply to a direct push could turn into another submission.
    /// A normal successful push needs no extra network round trip.
    fn push_direct(&self, edits: &[Edit]) -> Result<DirectPush> {
        let mut args = self.push_args(edits);
        args.insert(2, "--porcelain".into());
        let result = self
            .repo
            .output_env(&args, None, &[("LC_ALL", "C")])
            .map_err(|_| Error::UncertainPush)?;
        if result.status.success() {
            return Ok(DirectPush::Acknowledged);
        }
        let mut read = vec!["ls-remote", "--refs", "--exit-code", self.url.as_str()];
        read.extend(edits.iter().map(|(name, _, _)| name.as_str()));
        let observed = self
            .repo
            .bytes(&read, None)
            .map_err(|_| Error::UncertainPush)?;
        let outcome = reconcile(
            edits,
            &self.target,
            &result.stdout,
            std::str::from_utf8(&observed).map_err(|_| Error::UncertainPush)?,
            &String::from_utf8_lossy(&result.stderr),
        )?;
        if matches!(outcome, DirectPush::Observed) {
            println!(
                "Direct push unacknowledged. All intended updates on {} observed remotely.",
                self.src.branch
            );
        }
        Ok(outcome)
    }

    /// The number of `record`'s batch PR while it holds a protected merge-queue group. Reads
    /// only; a record with no batch PR yet, or one that cannot be read, holds none.
    pub(super) fn holds_group(&self, record: &Value) -> Option<u64> {
        let tip = string(record, "tip")?;
        let name = guard::batch_name(string(record, "base")?, tip);
        let rows = crate::propose::prior_with_query(
            self.src.client,
            self.src.repository,
            self.src.branch,
            &name,
            GROUP_QUERY,
        )
        .ok()?;
        let row = rows.into_iter().find(|r| {
            string(r, "headRefOid") == Some(tip)
                && r.get("isCrossRepository") == Some(&Value::Bool(false))
        })?;
        let n = row.field("number").ok()?.number().ok()?;
        let pr = if row.get("isInMergeQueue").is_some() && row.get("mergeQueueEntry").is_some() {
            row
        } else {
            // A REST fallback needs a fresh read too. The earlier PR may be cached.
            self.src.pull_fresh(&[n]).ok()?.remove(&n)?.0
        };
        let group = pr
            .get("mergeQueueEntry")
            .and_then(|e| e.get("headCommit"))
            .and_then(|c| string(c, "oid"));
        (pr.get("isInMergeQueue") == Some(&Value::Bool(true)) && group.is_some()).then_some(n)
    }
    /// The other lane's batch PR, when it holds a protected merge-queue group right now.
    fn peer_holds(&self) -> Option<u64> {
        let peer = self.peer.borrow().clone()?;
        self.holds_group(&peer)
    }
    fn queue_instead(&self, lock: &str, row: &Value, why: String) -> Result<Option<bool>> {
        println!("Batch {} goes through the merge queue: {why}", short(row)?);
        self.change_record(lock, &with(row, "direct", Value::String(why))?)?;
        Ok(Some(true))
    }
    /// Some(progress) when the direct path handled this pass, None to use the merge queue.
    pub(super) fn direct(
        &mut self,
        refs: &Refs,
        lock: &str,
        row: &Value,
        m: &[Member],
        remaining: &[Value],
    ) -> Result<Option<bool>> {
        let Some(context) = self.direct.clone() else {
            return Ok(None);
        };
        if row.get("direct").is_some() || row.get("refused").is_some() || m.is_empty() {
            return Ok(None);
        }
        let base = row.field("base")?.string()?;
        let tip = row.field("tip")?.string()?;
        let target = refs.get(&self.target).ok_or("Missing target")?.clone();
        self.fetch([target.as_str(), base, tip])?;
        let landed = split::counted(row, 0, m.len())?;
        if self.repo.ancestor(tip, &target)? {
            println!(
                "Landed batch {} directly with {} source PRs.",
                short(row)?,
                m.len()
            );
            self.finish(refs, lock, &landed, m, remaining.to_vec())?;
            return Ok(Some(true));
        }
        if row.get("isolated_sibling").is_some_and(Value::truthy)
            && self
                .repo
                .text(&["rev-parse", &format!("{tip}^{{tree}}")], None)?
                != self
                    .repo
                    .text(&["rev-parse", &format!("{}^{{tree}}", m[0].1)], None)?
        {
            return self.queue_instead(
                lock,
                row,
                "isolated source requires its exact combined tree".into(),
            );
        }
        if target != base {
            return self.queue_instead(
                lock,
                row,
                format!("{} moved since the batch was built", self.src.branch),
            );
        }
        match self.src.verify(m) {
            Err(Error::Hold(_)) => return Ok(None),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        let numbers: Vec<u64> = m.iter().map(|(n, _)| *n).collect();
        let sources = self.src.pull_many(&numbers)?;
        for (n, h) in m {
            let pr = &sources.get(n).ok_or("Missing source PR")?.0;
            if !approved(pr)? {
                return self.queue_instead(lock, row, format!("#{n} is not approved"));
            }
            match self
                .src
                .status(pr, h, &context)
                .and_then(|s| string(s, "state"))
            {
                Some("SUCCESS") => {}
                None => {
                    return self.queue_instead(lock, row, format!("#{n} has no {context} status"))
                }
                Some(state) => {
                    return self.queue_instead(lock, row, format!("#{n}'s {context} is {state}"))
                }
            }
        }
        if self.exact {
            if let Some(why) = self.inexact(tip, m, &context)? {
                return self.queue_instead(lock, row, why);
            }
        }
        if let Some(why) = self.file_overlap(base, tip, m)? {
            return self.queue_instead(lock, row, why);
        }
        if let Some(n) = self.peer_holds() {
            return self.queue_instead(
                lock,
                row,
                format!("batch #{n} holds a protected merge-queue group, and landing directly would restart its run"),
            );
        }
        self.land(refs, lock, row, m, remaining).map(Some)
    }

    fn file_overlap(&self, base: &str, tip: &str, m: &[Member]) -> Result<Option<String>> {
        if m.len() > 1
            && crate::assembly::matches_disjoint(
                &self.repo,
                base,
                tip,
                m.iter().map(|(_, h)| h.as_str()),
            )?
        {
            return Ok(None);
        }
        let names = |from: &str, to: &str| -> Result<Vec<String>> {
            Ok(path_changes(&self.repo, from, to)?
                .iter()
                .map(|b| crate::json_paths::path_key(b))
                .collect())
        };
        let mut changes = Vec::new();
        for (n, h) in m {
            let from = self.repo.text(&["merge-base", h, base], None)?;
            changes.push((*n, names(&from, h)?, names(&from, base)?, names(h, tip)?));
        }
        Ok(overlap(self.src.branch, &changes, &names(base, tip)?))
    }
    /// Why `tip` is not exactly the tree its one source passed `context` on, if it is not: with
    /// `--direct-drift none` a direct landing never trusts that a change the branch made since
    /// the PR was tested cannot break it, however different the files.
    fn inexact(&self, tip: &str, m: &[Member], context: &str) -> Result<Option<String>> {
        let [(n, head)] = m else {
            return Ok(Some(format!(
                "{} PRs aboard: an exact landing takes one PR whose {context} ran on the tree that lands",
                m.len()
            )));
        };
        let tree = |c: &str| {
            self.repo
                .text(&["rev-parse", &format!("{c}^{{tree}}")], None)
        };
        Ok((tree(tip)? != tree(head)?).then(|| {
            format!(
                "#{n}'s {context} ran on a tree without what {} gained since, so it is tested again",
                self.src.branch
            )
        }))
    }
    /// Land a batch whose PR passed the full-suite status at its exact tip, built on the current
    /// target: the tree that was tested is the tree that lands. Some(progress) when it did.
    pub(super) fn direct_batch(
        &mut self,
        refs: &Refs,
        lock: &str,
        row: &Value,
        pr: &Value,
        m: &[Member],
        remaining: &[Value],
    ) -> Result<Option<bool>> {
        let Some(context) = self.direct.clone() else {
            return Ok(None);
        };
        let tip = row.field("tip")?.string()?;
        if row.get("refused").is_some()
            || refs.get(&self.target).map(String::as_str) != Some(row.field("base")?.string()?)
            || self
                .src
                .status(pr, tip, &context)
                .and_then(|s| string(s, "state"))
                != Some("SUCCESS")
        {
            return Ok(None);
        }
        if let Some(n) = self.peer_holds() {
            println!("Batch {} waits behind batch #{n} in the merge queue: that batch holds a protected group, and landing directly would restart its run.", short(row)?);
            return Ok(None);
        }
        self.land(refs, lock, row, m, remaining).map(Some)
    }

    /// The checks that GitHub lists on `commit`, each with whether PR `n` has to pass it.
    fn listed(&self, commit: &str, n: u64) -> Result<Vec<Value>> {
        let (owner, name) = self.src.repository.split_once('/').unwrap();
        let mut vars = object([
            ("o", owner.into()),
            ("r", name.into()),
            ("oid", commit.into()),
            ("n", n.into()),
            ("after", Value::Null),
        ]);
        let mut rows = Vec::new();
        let mut cursors = BTreeSet::new();
        loop {
            let data = self.src.query(AIR_QUERY, vars.clone())?;
            let page = ["repository", "object", "statusCheckRollup", "contexts"]
                .iter()
                .try_fold(&data, |v, key| v.get(key));
            let Some(page) = page else { break };
            rows.extend_from_slice(page.field("nodes")?.array()?);
            let next = page.get("pageInfo").filter(|p| {
                let more = p.get("hasNextPage");
                more == Some(&Value::Bool(true))
            });
            let Some(next) = next else { break };
            let after = next.field("endCursor")?.string()?;
            if !cursors.insert(after.to_owned()) {
                return Err("Repeated check cursor".into());
            }
            vars = with(&vars, "after", after.into())?;
        }
        Ok(rows)
    }

    /// The checks of `commit`: those GitHub lists on it for PR `n`, and the jobs of the runs its
    /// statuses name. A workflow that tests a commit from outside and posts a status keeps them there.
    fn air(&self, commit: &str, n: u64) -> Result<Air> {
        let repository = self.src.repository;
        let mut air = Air::default();
        let mut runs = BTreeMap::new();
        // The checks that the commit cannot land without, and whether each ended with no answer.
        let mut void = BTreeMap::new();
        let rows = self.listed(commit, n)?;
        for row in &rows {
            let flow = row.get("checkSuite").and_then(|s| s.get("workflowRun"));
            let flow = flow
                .and_then(|r| r.get("workflow"))
                .and_then(|w| string(w, "name"));
            let required = row.get("isRequired") == Some(&Value::Bool(true));
            if let Some(name) = string(row, "context") {
                let needed = required || self.src.asks_for(name, None);
                let pending = matches!(stands(row), "PENDING" | "EXPECTED");
                air.open |= pending;
                // The run that posts a pending status is at work.
                let state = match stands(row) {
                    "PENDING" => "IN_PROGRESS",
                    state => state,
                };
                air.add(name, state, [string(row, "createdAt"), None], needed);
                if let Some(id) =
                    string(row, "targetUrl").and_then(|u| guard::run_id(repository, u))
                {
                    *runs.entry(id).or_default() |= needed;
                    if needed {
                        air.owed |= pending;
                        air.runs.extend(id.parse::<u64>());
                    }
                }
            } else if let Some(name) = string(row, "name") {
                let needed = required || self.src.asks_for(name, Some(flow.unwrap_or("")));
                air.open |= string(row, "status") != Some("COMPLETED");
                let times = [string(row, "startedAt"), string(row, "completedAt")];
                air.add(name, stands(row), times, needed);
                if needed {
                    let ended = matches!(stands(row), "CANCELLED" | "STALE" | "STARTUP_FAILURE");
                    *void.entry(name).or_insert(true) &= ended;
                }
            }
        }
        air.owed |= void.into_values().any(|void| void);
        // Those behind what has to pass come first.
        let mut runs: Vec<(&str, bool)> = runs.into_iter().collect();
        runs.sort_by_key(|(_, needed)| !needed);
        for (id, needed) in runs.into_iter().take(3) {
            let path = format!("repos/{repository}/actions/runs/{id}/jobs?per_page=100");
            // The status itself still says how the run ended.
            let Ok(list) = self.src.client.get(&path) else {
                continue;
            };
            let jobs = list.get("jobs").and_then(|v| v.array().ok());
            for job in jobs.unwrap_or_default() {
                let times = [string(job, "started_at"), string(job, "completed_at")];
                let name = string(job, "name").unwrap_or("");
                air.add(name, stands(job), times, needed);
            }
        }
        Ok(air)
    }

    /// The failed check, by name and with the page of its run, for which batch PR `n` will not land
    /// whatever lit's own two say: one that the branch requires as well.
    pub(super) fn lost(&self, n: u64, tip: &str) -> Option<(String, Value)> {
        match self.listed(tip, n) {
            Ok(rows) => lost(&rows),
            Err(e) => {
                println!("Could not read the checks of batch #{n}: {e}");
                None
            }
        }
    }

    /// Whether batch PR `n`, which has passed all it has to, should land although other checks of it
    /// failed or still run. GitHub would let it. One that runs may be what brings the status for
    /// landing directly, so lit waits for that, while they show signs of life.
    pub(super) fn enough(&self, n: u64, pr: &Value, row: &Value) -> Result<bool> {
        let tip = row.field("tip")?.string()?;
        let Some(context) = &self.direct else {
            return Ok(true);
        };
        let status = self.src.status(pr, tip, context);
        let pending = match status.and_then(|s| string(s, "state")) {
            Some("PENDING" | "EXPECTED") => true,
            Some(_) => return Ok(true),
            None => false,
        };
        let Ok(air) = self.air(tip, n) else {
            return Ok(false);
        };
        let silent = Self::quiet(row, &air)?.is_none_or(|age| age >= STALLED);
        Ok(if pending {
            // Its run tells whether it still works on that.
            silent && !self.at_work(&air.runs).unwrap_or(true)
        } else {
            silent || !air.open
        })
    }

    /// For how many seconds nothing has happened to batch PR `n`, where that is so long that nothing
    /// ever will: GitHub can lose a run, and one that was cancelled leaves its status pending. Only
    /// where the batch waits for a run of this repository, as it does until lit's own status is
    /// `posted`: a person or another service may take as long as they like. Each time in a row it
    /// takes twice as long, up to eight times.
    pub(super) fn forsaken(&self, n: u64, row: &Value, posted: bool) -> Result<Option<i64>> {
        let limit = STALLED << silences(row).min(3);
        if seconds(row.field("started")?.string()?, &now()?)? < limit {
            return Ok(None);
        }
        // What cannot be read counts as running.
        Ok(self.silence_of(n, row, posted, limit).unwrap_or(None))
    }
    fn silence_of(&self, n: u64, row: &Value, posted: bool, limit: i64) -> Result<Option<i64>> {
        let tip = row.field("tip")?.string()?;
        let air = self.air(tip, n)?;
        let age = Self::quiet(row, &air)?.filter(|age| *age >= limit);
        let Some(age) = age.filter(|_| air.owed || !posted) else {
            return Ok(None);
        };
        let Some(mut runs) = self.unfinished(tip)? else {
            return Ok(None);
        };
        runs.extend(&air.runs);
        if self.at_work(&runs)? {
            return Ok(None);
        }
        // Nothing tells of a run that tests the commit from outside until it posts its status.
        let sure = air.owed || age >= limit / STALLED * LONGEST || self.at_home(row)?;
        Ok(sure.then_some(age))
    }

    /// Whether the workflow that posts lit's status runs for the commit itself, as it did for the
    /// first PR aboard batch `row`. A run that tests it from outside belongs to another commit.
    fn at_home(&self, row: &Value) -> Result<bool> {
        let aboard = members(row.field("members")?)?;
        let (n, head) = aboard.first().ok_or("Missing source PR")?;
        let (pr, _) = self.src.pull(*n)?;
        let page = self
            .src
            .trusted(&pr, head)
            .and_then(|s| string(s, "targetUrl"));
        let Some(id) = page.and_then(|u| guard::run_id(self.src.repository, u)) else {
            return Ok(false);
        };
        let path = format!("repos/{}/actions/runs/{id}", self.src.repository);
        Ok(string(&self.src.client.get(&path)?, "head_sha") == Some(head))
    }

    /// The runs for the commit `tip` that are not over. None where one of them waits for its turn or for
    /// someone's approval.
    fn unfinished(&self, tip: &str) -> Result<Option<BTreeSet<u64>>> {
        let repository = self.src.repository;
        let path = format!("repos/{repository}/actions/runs?head_sha={tip}&per_page=100");
        let mut runs = BTreeSet::new();
        for run in self
            .src
            .client
            .get(&path)?
            .field("workflow_runs")?
            .array()?
        {
            match string(run, "status") {
                Some("completed") => (),
                Some("pending" | "waiting") => return Ok(None),
                _ => {
                    runs.insert(run.field("id")?.number()?);
                }
            }
        }
        Ok(Some(runs))
    }

    /// Whether a job of one of `runs` is still to end. A run that never got one is lost.
    fn at_work(&self, runs: &BTreeSet<u64>) -> Result<bool> {
        let repository = self.src.repository;
        for id in runs {
            let path = format!("repos/{repository}/actions/runs/{id}/jobs?per_page=100");
            let list = self.src.client.get(&path)?;
            let jobs = list.field("jobs")?.array()?;
            // Those of a run with more than fit on the page may still run.
            let all = list.get("total_count").and_then(|c| c.number().ok());
            let over = |job: &Value| string(job, "status") == Some("completed");
            if all.is_some_and(|all| all > jobs.len() as u64) || !jobs.iter().all(over) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Seconds since batch `row` last showed a sign of life: it left, or a check began or ended.
    fn quiet(row: &Value, air: &Air) -> Result<Option<i64>> {
        let now = now()?;
        // A time slightly ahead is a clock that differs from GitHub's.
        Ok([string(row, "started"), air.moved.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|t| seconds(t, &now).ok())
            .filter(|age| *age > -300)
            .min())
    }

    /// Whether the proven PR `n` at `head` may land ahead of the batch in flight `row`. Landing it
    /// starts the batch over, so one PR gains a round and each other PR aboard loses one. That may
    /// throw away at most `OVERTAKE_LOSS`, 20 PR-minutes: how long the batch has flown times the
    /// others aboard. That is 20 minutes of a batch with one other PR and about 3 minutes of a
    /// batch with seven, about what waiting for one more flight costs the PR that wanted to go
    /// alone. A batch that already lost its turn keeps it. Not longer than it is worth: a batch that
    /// failed a check it has to pass will not land, and one that shows no sign of life for an hour
    /// is stuck, not nearly done. A test that takes longer shows none in between, so it is twice as
    /// long as the longest took for the PR.
    fn gate(&self, row: &Value, n: u64, head: &str) -> Result<Gate> {
        let aboard = members(row.field("members")?)?;
        let others = aboard.iter().filter(|(other, _)| *other != n).count() as i64;
        let retry = row.get("retry_after_overtake").is_some_and(Value::truthy);
        let tip = row.field("tip")?.string()?;
        let air = self.flying.get().map(|batch| self.air(tip, batch));
        // Checks that cannot be read say nothing.
        let air = air.and_then(Result::ok).unwrap_or_default();
        let own = std::cell::OnceCell::new();
        let own = || own.get_or_init(|| self.air(head, n).unwrap_or_default());
        // One that is red on the waiting PR too, which passed all it has to, decides nothing.
        let red = air.red.iter().filter(|(_, needed)| **needed);
        if let Some((check, _)) = { red }.find(|(name, _)| !own().red.contains_key(*name)) {
            return Ok(Gate::Red(check.clone()));
        }
        let quiet = Self::quiet(row, &air)?;
        if quiet.is_none_or(|age| age >= STALLED && age >= 2 * own().longest) {
            return Ok(Gate::Open);
        }
        let flown = seconds(row.field("started")?.string()?, &now()?)?.max(0);
        let s = if others == 1 { "" } else { "s" };
        Ok(if retry {
            Gate::Shut("is retrying after a direct landing".into())
        } else if flown * others > OVERTAKE_LOSS {
            Gate::Shut(format!("has {others} other PR{s} aboard and has flown {flown}s, and landing directly would start them over"))
        } else {
            Gate::Open
        })
    }

    /// Lands a ready PR on its own when nothing is left to test for it: its head already holds
    /// the branch's tip and passed the direct-landing status, so the branch fast-forwards to the
    /// exact commit that was tested. With a batch in flight, a PR waiting at the gate is tried
    /// first, then one aboard it; the batch was built on the old tip and can no longer land as
    /// tested, so the same push recollects it on the new one, and `gate` says when that costs more
    /// than it gains. A batch with a failed check is not recollected as it was: what failed
    /// together is tested apart, or the next batch would fail the same way. Without a flight, it
    /// runs before a new batch is cut, so a proven PR is not tested again inside a batch. A batch
    /// that holds a protected merge-queue group is not overtaken, nor one isolating a suspect
    /// group: ready PRs already fly beside that in the parallel lane. Only with `--direct-drift
    /// none`: there a batch of two never lands directly, while the file rule can land proven PRs
    /// together. True when it landed.
    pub(super) fn overtake(&mut self, refs: &Refs, lock: &str, row: &Value) -> Result<bool> {
        let Some(context) = self.direct.clone().filter(|_| self.exact) else {
            return Ok(false);
        };
        if row.get("closing").is_some()
            || row.get("isolating").is_some_and(Value::truthy)
            || row.get("successor_of").is_some()
            || row.get("individual").is_some_and(Value::truthy)
            || row.get("originals").is_some()
        {
            return Ok(false);
        }
        let Some(target) = refs.get(&self.target).cloned() else {
            return Ok(false);
        };
        let flight = string(row, "tip").map(|t| t.chars().take(12).collect::<String>());
        let aboard: BTreeSet<u64> = match (&flight, row.get("members")) {
            (Some(_), Some(m)) => members(m)?.into_iter().map(|(n, _)| n).collect(),
            _ => BTreeSet::new(),
        };
        let (waiting, riding): (Vec<Member>, Vec<Member>) = Self::pins(refs)
            .into_iter()
            .filter(|(n, _)| aboard.contains(n) || self.in_scan(*n))
            .partition(|(n, _)| !aboard.contains(n));
        let mut found = None;
        'search: for group in [waiting, riding] {
            if group.is_empty() {
                continue;
            }
            let heads: Vec<_> = group.iter().map(|(_, h)| h.as_str()).collect();
            let current = self.up_to_date(&target, &heads)?;
            let ahead: Vec<_> = group
                .iter()
                .filter(|(_, h)| current.contains(h.as_str()))
                .collect();
            // Only one source can fast-forward the branch. Stop issuing GitHub
            // queries once the first eligible head in admission order is known.
            for part in ahead.chunks(guard::MANY) {
                let sources = self
                    .src
                    .pull_fresh(&part.iter().map(|(n, _)| *n).collect::<Vec<_>>())?;
                found = part.iter().find_map(|(n, h)| {
                    let (pr, pin) = sources.get(n)?;
                    if pin.as_ref() != Some(h) || !matches!(self.src.eligibility(pr, h), Ok(None)) {
                        return None;
                    }
                    let status = self.src.status(pr, h, &context)?;
                    (string(status, "state") == Some("SUCCESS")).then(|| {
                        (
                            *n,
                            h.clone(),
                            string(status, "createdAt").map(str::to_owned),
                        )
                    })
                });
                if found.is_some() {
                    break 'search;
                }
            }
        }
        let Some((n, h, green)) = found else {
            return Ok(false);
        };
        let branch = self.src.branch;
        let mut edits = vec![
            (pin(n), h.clone(), String::new()),
            (self.target.clone(), target.clone(), h.clone()),
        ];
        let mut red = None;
        if let Some(t) = &flight {
            match self.gate(row, n, &h)? {
                Gate::Open => (),
                Gate::Red(check) => red = Some(check),
                Gate::Shut(why) => {
                    println!(
                        "#{n} passed its {context} on {branch}'s tip but waits: batch {t} {why}."
                    );
                    return Ok(false);
                }
            }
            if let Some(batch) = self.holds_group(row) {
                println!("#{n} passed its {context} on {branch}'s tip but waits: batch #{batch} holds a protected merge-queue group, and landing directly would restart its run.");
                return Ok(false);
            }
            let rest = span(row, "remaining")?;
            let plan = if red.is_some() {
                let mut m = members(row.field("members")?)?;
                m.retain(|(other, _)| *other != n);
                let pending = Value::Array(split::apart(&m, rest));
                object([("remove", rows(&[])), ("pending", pending)])
            } else {
                object([
                    ("remove", rows(&[])),
                    ("pending", Value::Array(rest)),
                    ("overtaken", Value::Bool(true)),
                ])
            };
            let next = self.record(&with(row, "closing", plan)?, lock)?;
            edits.push((self.active.clone(), lock.to_owned(), next));
        }
        match self.push_direct(&edits)? {
            DirectPush::Acknowledged => {}
            DirectPush::Observed => return Ok(true),
            DirectPush::Refused(reason) => {
                println!("#{n} did not land on its own: {branch} refused lit's push: {reason}");
                return Ok(false);
            }
        }
        let end = now().ok();
        let ahead = flight
            .as_ref()
            .map_or(String::new(), |t| format!(" ahead of batch {t}"));
        println!(
            "Landed #{n} directly on {branch}{ahead}: its {context} passed on {}, which already holds {branch}'s tip, so {branch} moved to the exact commit that was tested.",
            &h[..12]
        );
        if let (Some(green), Some(end)) = (green.as_deref(), end.as_deref()) {
            if let Ok(t) = seconds(green, end) {
                if t >= 0 {
                    println!("Source #{n} checks-to-main: {t}s");
                }
            }
        }
        match (&flight, &red) {
            (Some(t), Some(check)) => println!("Batch {t} was built on the old {branch}, and its {check} had failed: testing its PRs again apart from the others."),
            (Some(t), None) => println!("Batch {t} was built on the old {branch}; recollecting it."),
            _ => (),
        }
        self.landed_notes(
            &format!("#{n}"),
            &Value::Object(Map::new()),
            &[(n, h)],
            end.as_deref(),
        );
        Ok(true)
    }
    /// Push the batch tip to the target in the same atomic push that closes the batch.
    fn land(
        &self,
        refs: &Refs,
        lock: &str,
        row: &Value,
        m: &[Member],
        remaining: &[Value],
    ) -> Result<bool> {
        let base = row.field("base")?.string()?;
        let tip = row.field("tip")?.string()?;
        let landed = split::counted(row, 0, m.len())?;
        let mut edits = self.finish_edits(refs, lock, &landed, m, remaining.to_vec(), &[])?;
        edits.push((self.target.clone(), base.into(), tip.into()));
        match self.push_direct(&edits)? {
            DirectPush::Acknowledged => {}
            DirectPush::Observed => return Ok(true),
            DirectPush::Refused(reason) => {
                let why = format!("{} refused lit's push: {reason}", self.src.branch);
                println!("Batch {} goes through the merge queue: {why}", short(row)?);
                self.change_record(lock, &with(row, "refused", Value::String(why))?)?;
                return Ok(true);
            }
        }
        let end = now().ok();
        log_round(row, end.as_deref(), true);
        let list = m
            .iter()
            .map(|(n, _)| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "Landed batch {} directly on {} with {} source PRs: {list}.",
            short(row)?,
            self.src.branch,
            m.len()
        );
        self.landed_notes(&format!("Batch {}", short(row)?), row, m, end.as_deref());
        Ok(true)
    }
}

/// The line of a refused push that says why: what the remote said, else git's rejection line.
pub(super) fn refusal(said: &str) -> String {
    let said = said.strip_prefix("git push:").unwrap_or(said);
    let lines: Vec<&str> = said.lines().map(str::trim).collect();
    let remote = lines.iter().find_map(|l| {
        l.strip_prefix("remote:")
            .map(str::trim)
            .filter(|r| !r.is_empty())
    });
    let line = remote
        .or_else(|| lines.iter().copied().find(|l| l.contains("rejected]")))
        .or_else(|| lines.iter().rev().copied().find(|l| !l.is_empty()))
        .unwrap_or("");
    line.chars().take(200).collect()
}

fn short(row: &Value) -> Result<String> {
    Ok(row.field("tip")?.string()?.chars().take(12).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn reconcile_requires_all_edits_and_a_definite_outcome() {
        let edits = [
            ("pin".into(), "head".into(), "".into()),
            ("active".into(), "lock".into(), "next".into()),
            ("main".into(), "base".into(), "tip".into()),
        ];
        let check =
            |rows: &str, report: &str| reconcile(&edits, "main", report.as_bytes(), rows, "");
        let after = "tip\tmain\nnext\tactive\n";
        let before = "lock\tactive\nbase\tmain\nhead\tpin\n";
        let refused = "!\ttip:main\t[remote rejected] (protected branch)\n";
        assert!(matches!(check(after, ""), Ok(DirectPush::Observed)));
        assert!(matches!(check(before, refused), Ok(DirectPush::Refused(_))));
        for invalid in [
            "",
            after.trim_end(),
            &format!("{after}head\tpin\n"),
            &after.repeat(2),
            "tip\tmain\n",
            "tip\tmain\nlock\tactive\n",
            "later\tmain\nnext\tactive\n",
        ] {
            assert!(matches!(check(invalid, refused), Err(Error::UncertainPush)));
        }
        for uncertain in [
            "",
            &refused.repeat(2),
            "!\ttip:other\t[remote rejected]\n",
            "!\ttip:main\t[remote failure] (remote failed to report status)\n",
        ] {
            assert!(matches!(
                check(before, uncertain),
                Err(Error::UncertainPush)
            ));
        }
    }
    #[test]
    fn a_refusal_names_what_the_remote_said() {
        let said = "git push: remote: \nremote: error: GH013: Repository rule violations found for refs/heads/main.\n ! [remote rejected] main -> main (push declined due to repository rule violations)\nerror: failed to push some refs to 'x'";
        assert_eq!(
            refusal(said),
            "error: GH013: Repository rule violations found for refs/heads/main."
        );
        assert_eq!(
            refusal("git push: ! [rejected] main -> main (stale info)\nerror: failed"),
            "! [rejected] main -> main (stale info)"
        );
    }
    #[test]
    fn disjoint_members_land_and_any_shared_file_goes_to_the_queue() {
        let clean = vec![
            (
                1,
                s(&["web/a.ts"]),
                s(&["docs/x.md"]),
                s(&["docs/x.md", "psa/b.sql"]),
            ),
            (2, s(&["psa/b.sql"]), s(&[]), s(&["web/a.ts"])),
        ];
        assert_eq!(
            overlap("main", &clean, &s(&["web/a.ts", "psa/b.sql"])),
            None
        );
        let mut shared = clean.clone();
        shared[1].1.push("web/a.ts".into());
        assert_eq!(
            overlap("main", &shared, &s(&[])).unwrap(),
            "#1 and #2 both changed web/a.ts"
        );
        let mut drift = clean.clone();
        drift[0].2.push("web/a.ts".into());
        assert_eq!(
            overlap("main", &drift, &s(&[])).unwrap(),
            "#1 and main both changed web/a.ts"
        );
        let mut lost = clean.clone();
        lost[1].3.push("psa/b.sql".into());
        assert_eq!(
            overlap("main", &lost, &s(&[])).unwrap(),
            "the batch does not keep #2's psa/b.sql"
        );
        assert_eq!(
            overlap("main", &clean, &s(&["web/a.ts", "ci.yml"])).unwrap(),
            "the batch changes ci.yml outside its PRs"
        );
    }
}
