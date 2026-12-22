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
/// A batch's first hour, in seconds: the loss limit holds only this long, and so does the retry an
/// overtaken batch is promised. A batch older than that is stuck, not nearly done.
const FIRST_HOUR: i64 = 3600;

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

    /// Lands a ready PR on its own when nothing is left to test for it: its head already holds
    /// the branch's tip and passed the direct-landing status, so the branch fast-forwards to the
    /// exact commit that was tested. With a batch in flight, a PR waiting at the gate is tried
    /// first, then one aboard it; the batch was built on the old tip and can no longer land as
    /// tested, so the same push recollects it on the new one. Without a flight, it runs before
    /// a new batch is cut, so a proven PR is not tested again inside a batch. A batch that holds
    /// a protected merge-queue group is not overtaken, nor one isolating a suspect group: ready
    /// PRs already fly beside that in the parallel lane. Only with `--direct-drift none`: there a
    /// batch of two never lands directly, while the file rule can land proven PRs together.
    /// Give a displaced batch one uninterrupted retry. Bound the hold so a
    /// stalled check cannot block all independent direct landings forever.
    /// In a batch's first hour, overtaking may throw away at most `OVERTAKE_LOSS`, 20 PR-minutes: how long the batch has
    /// flown times the other PRs aboard. That is 20 minutes of a batch with one other PR and about
    /// 3 minutes of a batch with seven, about what waiting for one more flight costs the PR that
    /// wanted to go alone. A PR that is alone aboard costs nobody else and may always land. After the
    /// first hour the batch is stuck, and this limit no longer applies.
    /// True when it landed.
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
        if row.get("retry_after_overtake").is_some_and(Value::truthy)
            && (0..FIRST_HOUR).contains(&seconds(row.field("started")?.string()?, &now()?)?)
        {
            println!("Batch {} is retrying after a direct landing. Waiting for its checks before another overtake.", short(row)?);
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
            for part in ahead.chunks(guard::SOURCE_BATCH) {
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
        if let Some(t) = &flight {
            let others = (aboard.len() - usize::from(aboard.contains(&n))) as i64;
            let flown = seconds(row.field("started")?.string()?, &now()?)?.max(0);
            if flown < FIRST_HOUR && flown * others > OVERTAKE_LOSS {
                let s = if others == 1 { "" } else { "s" };
                println!("#{n} passed its {context} on {branch}'s tip but waits: batch {t} has {others} other PR{s} aboard and has flown {flown}s, and landing directly would start them over.");
                return Ok(false);
            }
            if let Some(batch) = self.holds_group(row) {
                println!("#{n} passed its {context} on {branch}'s tip but waits: batch #{batch} holds a protected merge-queue group, and landing directly would restart its run.");
                return Ok(false);
            }
            let plan = object([
                ("remove", rows(&[])),
                ("pending", Value::Array(span(row, "remaining")?)),
                ("overtaken", Value::Bool(true)),
            ]);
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
        if let Some(t) = &flight {
            println!("Batch {t} was built on the old {branch}; recollecting it.");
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
