use super::*;
use guard::{approved, batch_name, pin, rejected};
use ledger::Cut;
/// The most likely a flight in the air may be to go red for `--stack-depth auto` to stack behind it.
const STACK_RED_LIMIT: f64 = 0.25;
use std::time::Duration;
const REMOVED: &str = "REMOVED_FROM_MERGE_QUEUE_EVENT";
enum Step {
    Changed,
    Waiting,
    Idle,
}

impl Intake<'_> {
    fn enqueue(&self, pr: &Value, head: &str) -> Result<()> {
        self.src.query("mutation($pr:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$pr,expectedHeadOid:$head}){mergeQueueEntry{position}}}",object([("pr",pr.field("id")?.clone()),("head",head.into())]))?;
        Ok(())
    }
    fn batch_pr(&self, record: &Value, withdrawn: bool) -> Result<Value> {
        let tip = record.field("tip")?.string()?;
        let name = batch_name(record.field("base")?.string()?, tip);
        let find = || -> Result<Option<Value>> {
            let mut rows = crate::propose::prior(
                self.src.client,
                self.src.repository,
                self.src.branch,
                &name,
            )?
            .into_iter()
            .filter(|v| v.get("isCrossRepository") == Some(&Value::Bool(false)));
            let row = rows.next();
            if rows.next().is_some()
                || row
                    .as_ref()
                    .is_some_and(|r| string(r, "headRefOid") != Some(tip))
            {
                return Err(hold("The batch branch or PR was replaced"));
            }
            Ok(row)
        };
        if let Some(row) = find()? {
            return Ok(row);
        }
        if withdrawn {
            return Err(hold("Source readiness was withdrawn"));
        }
        let m = members(record.field("members")?)?;
        self.src.aboard(&m)?;
        let nums = m
            .iter()
            .map(|(n, _)| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let body=format!("lit collected the following ready source revisions before native queue admission. The protected merge-group workflow validates the combined change.\n\n{}\n",m.iter().map(|(n,h)|format!("- #{n} at \x60{h}\x60")).collect::<Vec<_>>().join("\n"));
        let url = crate::propose::create(
            self.src.client,
            self.src.repository,
            self.src.branch,
            &name,
            &format!("lit batch for {}", &nums[..nums.len().min(180)]),
            &body,
            false,
        )?;
        println!("{url}");
        find()?.ok_or_else(|| "New batch PR is not visible yet".into())
    }
    fn submit(
        &self,
        n: u64,
        head: &str,
        pr: &Value,
        pinned: Option<&str>,
        started: &str,
    ) -> Result<bool> {
        if string(pr, "headRefOid") == Some(head)
            && pr.get("isInMergeQueue") == Some(&Value::Bool(true))
        {
            println!("Original PR #{n} is in the protected queue.");
        } else if pinned == Some(head) {
            if let Some(reason) = self.src.eligibility(pr, head)? {
                if reason.contains("(UNKNOWN)") {
                    return Ok(false);
                }
                println!("Released #{n}: {reason}");
            } else {
                let timeline = self.src.timeline(
                    n,
                    REMOVED,
                    "... on RemovedFromMergeQueueEvent{createdAt}",
                )?;
                let removed = timeline
                    .last()
                    .map(|v| date(v.field("createdAt")?.string()?))
                    .transpose()?;
                let started = date(started)?;
                if removed.is_some_and(|r| r >= started) {
                    println!("Original PR #{n} already left the native queue.");
                } else {
                    self.enqueue(pr, head)?;
                    println!("Submitted original PR #{n} to the protected queue.");
                }
            }
        }
        Ok(true)
    }
    fn originals(&self, refs: &Refs, lock: &str, row: &Value) -> Result<Step> {
        let pins = Self::pins(refs);
        let mut originals = span(row, "originals")?;
        let tracked = originals
            .iter()
            .map(|r| {
                let [n, h, _] = r.array()? else {
                    return Err("Invalid original intake record".into());
                };
                Ok((n.number()?, h.string()?.to_owned()))
            })
            .collect::<Result<BTreeSet<_>>>()?;
        let started = now()?;
        let len = originals.len();
        originals.extend(
            pins.into_iter()
                .filter(|p| !tracked.contains(p))
                .map(|(n, h)| {
                    Value::Array(vec![n.into(), Value::String(h), started.as_str().into()])
                }),
        );
        if len != originals.len() {
            let parent = if lock.is_empty() {
                refs.get(&self.target).ok_or("Missing target")?
            } else {
                lock
            };
            self.fetch([parent])?;
            self.push(vec![(
                self.active.clone(),
                lock.into(),
                self.record(&object([("originals", Value::Array(originals))]), parent)?,
            )])?;
            return Ok(Step::Changed);
        }
        if originals.is_empty() {
            if !lock.is_empty() {
                self.finish(refs, lock, row, &[], vec![])?;
            }
            return Ok(Step::Idle);
        }
        let found = self
            .src
            .pull_many(&tracked.iter().map(|(n, _)| *n).collect::<Vec<_>>())?;
        let mut pending = vec![];
        let mut done = vec![];
        for r in originals {
            let a = r.array()?;
            let n = a[0].number()?;
            let head = a[1].string()?;
            let (pr, pin) = &found[&n];
            if self.submit(n, head, pr, pin.as_deref(), a[2].string()?)? {
                done.push((n, head.into()));
            } else {
                pending.push(r);
            }
        }
        if pending.is_empty() {
            self.finish(refs, lock, row, &done, vec![])?;
        } else if done.is_empty() {
            return Ok(Step::Waiting);
        } else {
            let next = self.record(&object([("originals", Value::Array(pending))]), lock)?;
            let mut edits: Vec<_> = done
                .into_iter()
                .filter(|(n, h)| refs.get(&pin(*n)) == Some(h))
                .map(|(n, h)| (pin(n), h, String::new()))
                .collect();
            edits.push((self.active.clone(), lock.into(), next));
            self.push(edits)?;
        }
        Ok(Step::Changed)
    }
    fn wait_reason(&mut self, n: u64, row: &Value, reason: String) -> Result<bool> {
        let current = now()?;
        let age = seconds(row.field("started")?.string()?, &current)?;
        let oldest = row
            .get("source_green_at")
            .map(Value::object)
            .transpose()?
            .into_iter()
            .flat_map(|m| m.values())
            .map(|v| date(v.string()?))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .min();
        let notice = (n, reason, age.div_euclid(120));
        if self.last_wait.as_ref() != Some(&notice) {
            let source = if let Some(t) = oldest {
                format!(
                    ", {}s since oldest source check passed (target 120s)",
                    seconds(&t.to_string(), &current)?
                )
            } else {
                String::new()
            };
            println!("Batch #{n}, {age}s since intake{source}: {}", notice.1);
            self.last_wait = Some(notice);
        }
        Ok(false)
    }
    fn checked(
        &mut self,
        refs: &Refs,
        lock: &str,
        row: &Value,
        pr: &Value,
        removal: Option<&Value>,
    ) -> Result<bool> {
        let n = pr.field("number")?.number()?;
        let tip = row.field("tip")?.string()?;
        let (o, r) = self.src.repository.split_once('/').unwrap();
        let queue=self.src.query("query($o:String!,$r:String!,$b:String!){repository(owner:$o,name:$r){mergeQueue(branch:$b){entries(last:1){nodes{pullRequest{number headRefOid} headCommit{oid}}}}}}",object([("o",o.into()),("r",r.into()),("b",self.src.branch.into())]))?;
        let queue = queue.field("repository")?.field("mergeQueue")?;
        if queue == &Value::Null {
            return Err(hold("The protected merge queue is unavailable"));
        }
        let predecessor = queue.field("entries")?.field("nodes")?.array()?.first();
        let predhead = predecessor
            .and_then(|p| p.get("headCommit"))
            .and_then(|p| string(p, "oid"));
        if let Some(expected) = self.staged_after(row) {
            if predhead.is_none()
                || predecessor.and_then(|p| p.get("pullRequest")) != Some(expected)
            {
                return self.wait_reason(
                    n,
                    row,
                    format!(
                        "waiting for native predecessor #{}",
                        expected.field("number")?.number()?
                    ),
                );
            }
        }
        if let (Some(pred), Some(h)) = (predecessor, predhead) {
            if !self
                .preview
                .as_ref()
                .is_some_and(|(a, b, _)| a == h && b == tip)
            {
                self.fetch([h])?;
                let result = self
                    .repo
                    .output(&["merge-tree", "--write-tree", h, tip], None)?;
                let conflict = match result.status.code() {
                    Some(0) => false,
                    Some(1) => true,
                    _ => return Err("Could not preview the native queue commit".into()),
                };
                if conflict {
                    crate::merge::write_json(
                        &self
                            .repo
                            .path()
                            .join("lit-state/queue-conflicts")
                            .join(format!("{h}-{tip}.json")),
                        &object([
                            (
                                "predecessor",
                                pred.field("pullRequest")?.field("number")?.clone(),
                            ),
                            ("predecessor_head", h.into()),
                            ("batch_head", tip.into()),
                            (
                                "git_merge",
                                Value::String(String::from_utf8_lossy(&result.stdout).into_owned()),
                            ),
                        ]),
                    )?;
                }
                self.preview = Some((h.into(), tip.into(), conflict));
            }
            if self.preview.as_ref().unwrap().2 {
                return self.wait_reason(
                    n,
                    row,
                    format!(
                        "overlap with native PR #{}; keeping the checked batch together",
                        pred.field("pullRequest")?.field("number")?.number()?
                    ),
                );
            }
        }
        if let Some(removal) = removal {
            if predecessor.is_some() && predhead.is_none() {
                return self.wait_reason(
                    n,
                    row,
                    "waiting for the preceding native entry to acquire a test commit".into(),
                );
            }
            let boundary = predhead.unwrap_or(refs.get(&self.target).ok_or("Missing target")?);
            let event = removal.field("id")?;
            let retry = row.get("conflict_retry");
            if retry.and_then(|r| r.get("event")) != Some(event) {
                if retry.and_then(|r| string(r, "boundary")) == Some(boundary) {
                    println!("Native queue rejected batch #{n} twice on the same boundary; returning its sources for review.");
                    self.close_later(
                        lock,
                        row,
                        &members(row.field("members")?)?,
                        span(row, "remaining")?,
                    )?;
                } else {
                    self.change_record(
                        lock,
                        &with(
                            row,
                            "conflict_retry",
                            object([("event", event.clone()), ("boundary", boundary.into())]),
                        )?,
                    )?;
                }
                return Ok(true);
            }
        }
        if self.staged_after(row).is_some() && !row.get("stacked").is_some_and(Value::truthy) {
            // Only a flight that was queued behind another can have a failure that is not its own.
            self.change_record(lock, &with(row, "stacked", Value::Bool(true))?)?;
        }
        self.enqueue(pr, tip)?;
        println!("Enqueued batch #{n} on its exact head.");
        Ok(false)
    }
    /// Whether the protected group is built directly on the branch, so that a failure of it is
    /// this batch's own and not a predecessor's.
    fn group_on_branch(&mut self, refs: &Refs, group: &str) -> bool {
        let Some(target) = refs.get(&self.target) else {
            return false;
        };
        self.fetch([target.as_str(), group]).is_ok()
            && self
                .repo
                .ancestor(&format!("{group}^1"), target)
                .unwrap_or(false)
    }
    fn advance(&mut self, refs: &Refs, lock: &str, row: &Value) -> Result<bool> {
        self.group_seen.set(false);
        self.flying.set(None);
        let m = members(row.field("members")?)?;
        let remaining = span(row, "remaining")?;
        if row.get("individual").is_some_and(Value::truthy) {
            let (n, h) = m.first().ok_or("Missing original PR")?;
            let (pr, pin) = self.src.pull(*n)?;
            if !self.submit(*n, h, &pr, pin.as_deref(), row.field("started")?.string()?)? {
                return Ok(false);
            }
            self.finish(refs, lock, row, &m, remaining)?;
            return Ok(true);
        }
        // A Git ref just deleted by the tick may still appear in GraphQL.
        // Find an existing wrapper to close or account for, but never open one.
        let withdrawn = row.get("ready_label").is_some()
            && m.iter()
                .any(|(n, h)| refs.get(&pin(*n)) != Some(h) || !self.in_scan(*n));
        if !withdrawn && row.get("successor_of").is_none() {
            if let Some(progress) = self.direct(refs, lock, row, &m, &remaining)? {
                return Ok(progress);
            }
        }
        let batch = match self.batch_pr(row, withdrawn) {
            Ok(v) => v,
            Err(Error::Hold(s)) if s.contains("(UNKNOWN)") => return Ok(false),
            Err(Error::Hold(s)) if !s.contains("batch branch") => {
                self.finish(refs, lock, row, &[], remaining)?;
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        let n = batch.field("number")?.number()?;
        self.flying.set(Some(n));
        let tip = row.field("tip")?.string()?;
        if string(&batch, "state") == Some("MERGED") {
            if self.staged_after(row).is_some() {
                return Ok(false); // Account for both landings in queue order after promotion.
            }
            let target = refs.get(&self.target).ok_or("Missing target")?;
            self.fetch([target.as_str()])?;
            if !self.repo.ancestor(tip, target)? {
                return Err(hold("Merged batch is not on the target branch"));
            }
            println!("Landed batch #{n} with {} source PRs.", m.len());
            log_round(row, string(&batch, "mergedAt"), true);
            self.finish(refs, lock, &split::counted(row, 0, m.len())?, &m, remaining)?;
            // After the closing push: a push that loses its race is retried, and must not repeat the notes.
            self.landed_notes(&format!("Batch #{n}"), row, &m, string(&batch, "mergedAt"));
            return Ok(true);
        }
        if let Some(plan) = row.get("closing") {
            if string(&batch, "state") == Some("OPEN") {
                self.src.client.patch(
                    &format!("repos/{}/pulls/{n}", self.src.repository),
                    object([("state", "closed".into())]),
                )?;
            }
            let reject = plan
                .get("reject")
                .map(members)
                .transpose()?
                .unwrap_or_default();
            self.finish_rejecting(
                refs,
                lock,
                row,
                &members(plan.field("remove")?)?,
                span(plan, "pending")?,
                &reject,
            )?;
            return Ok(true);
        }
        if string(&batch, "state") == Some("CLOSED") {
            println!("Batch #{n} closed; releasing its pins.");
            self.finish(refs, lock, row, &m, remaining)?;
            return Ok(true);
        }
        if withdrawn {
            println!("Withdrawing batch #{n}: source readiness was withdrawn or replaced");
            self.close_later(lock, row, &[], remaining)?;
            return Ok(true);
        }
        let running = match self.src.aboard(&m) {
            Ok((_, running)) => running,
            Err(Error::Hold(s)) => {
                if s.contains("(UNKNOWN)") {
                    return Ok(false);
                }
                println!("Withdrawing batch #{n}: {s}");
                self.close_later(lock, row, &[], remaining)?;
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        let pr = self.src.pull_batch(n)?;
        if string(&pr, "headRefOid") != Some(tip)
            || string(&pr, "baseRefName") != Some(self.src.branch)
        {
            return Err(hold("The batch PR was retargeted or its head was replaced"));
        }
        if pr.field("isDraft")?.boolean()? {
            if !self
                .src
                .timeline(n, "CONVERT_TO_DRAFT_EVENT", "__typename")?
                .is_empty()
            {
                return Ok(false);
            }
            let rest = self
                .src
                .client
                .get(&format!("repos/{}/pulls/{n}", self.src.repository))?;
            self.src.query("mutation($id:ID!){markPullRequestReadyForReview(input:{pullRequestId:$id}){clientMutationId}}",object([("id",rest.field("node_id")?.clone())]))?;
            return Ok(true);
        }
        if pr.field("isInMergeQueue")?.boolean()? {
            let entry = pr.get("mergeQueueEntry").unwrap_or(&Value::Null);
            let group = entry.get("headCommit").and_then(|c| string(c, "oid"));
            self.group_seen.set(group.is_some());
            if self.staged_after(row).is_none()
                && m.len() > 1
                && entry.get("position").and_then(|p| p.number().ok()) == Some(1)
            {
                let ours = group.filter(|g| {
                    let stacked = row.get("stacked").is_some_and(Value::truthy);
                    let own = !stacked || self.group_on_branch(refs, g);
                    if !own {
                        println!("Batch #{n}: group {} is not built on {} yet; its predecessor may own a failure.", &g[..12], self.src.branch);
                    }
                    own
                });
                if let Some(group) = ours {
                    match self.src.failed_queue_check(n, tip, group) {
                        Ok(Some(name)) => {
                            let age = seconds(row.field("started")?.string()?, &now()?)?;
                            println!("Batch #{n}: required check {name} failed on {group} after {age}s; splitting.");
                            let (remove, pending, why, tests) =
                                self.blame(n, row, &m, None, Some(group), remaining)?;
                            println!("Batch #{n}: {why}");
                            self.close_rejecting(
                                lock,
                                &split::counted(row, remove.len(), split::decided(&m, &pending)?)?,
                                &remove,
                                pending,
                                &remove,
                            )?;
                            self.return_to_authors(n, row, &remove, Some(name.as_str()), &tests)?;
                            return Ok(true);
                        }
                        Err(e) => println!("Could not read required queue checks: {e}"),
                        Ok(None) => (),
                    }
                }
            }
            if group.is_some()
                && !row.get("isolating").is_some_and(Value::truthy)
                && remaining.is_empty()
            {
                if self.stack == Stack::Plan {
                    self.plan_stack(refs, row, n, &m)?;
                } else if self.stack_depth(row)? >= 1 {
                    match self.start_successor(refs, lock, row, n, &m) {
                        Ok(true) => return Ok(true),
                        Err(Error::Hold(why)) => println!("Parallel lane held: {why}"),
                        Err(e) => return Err(e),
                        Ok(false) => (),
                    }
                }
            }
            let detail = group.map_or_else(
                || "waiting for a protected group commit".into(),
                |h| {
                    format!(
                        "protected group {} assigned",
                        h.chars().take(12).collect::<String>()
                    )
                },
            );
            return self.wait_reason(
                n,
                row,
                format!(
                    "native queue {}, position {}, {detail}",
                    string(entry, "state").unwrap_or("None"),
                    entry.get("position").map_or("None".into(), repr)
                ),
            );
        }
        let merge = pr.field("mergeStateStatus")?.string()?;
        if merge == "DIRTY" {
            if self.staged_after(row).is_some() {
                return self.wait_reason(
                    n,
                    row,
                    "waiting for predecessor settlement before recollecting a conflict".into(),
                );
            }
            println!("Batch #{n} conflicts with current main; recollecting.");
            self.close_later(lock, row, &[], remaining)?;
            return Ok(true);
        }
        let trusted = self.src.trusted(&pr, tip);
        let status = trusted.and_then(|t| string(t, "state"));
        let failed = |s: Option<&Value>| {
            let state = s.and_then(|s| string(s, "state"));
            matches!(state, Some("FAILURE" | "ERROR"))
        };
        let removed = if waiting_without_removal(&pr, status) {
            Vec::new()
        } else {
            self.src
                .timeline(n, REMOVED, "... on RemovedFromMergeQueueEvent{id reason}")?
        };
        let removal = removed.last();
        let reason = removal.and_then(|r| string(r, "reason"));
        // The name of the check that failed, and the status that names its run: what lit asks for,
        // the full test it would land the batch on, or something else that the branch requires.
        let full = self.direct.as_deref();
        let full = full.and_then(|c| Some((c, self.src.status(&pr, tip, c)?)));
        let lost = if failed(trusted) {
            Some((self.src.context.to_owned(), trusted.cloned()))
        } else if let Some((context, full)) = full.filter(|(_, s)| failed(Some(s))) {
            Some((context.to_owned(), Some(full.clone())))
        } else if merge == "BLOCKED" {
            self.lost(n, tip).map(|(name, page)| (name, Some(page)))
        } else {
            None
        };
        let red = lost.is_some();
        let green = !red
            && status == Some("SUCCESS")
            && approved(&pr)?
            // `UNSTABLE`: it can be merged, but a check that the branch does not require has not passed.
            && (merge == "CLEAN" || (merge == "UNSTABLE" && self.enough(n, &pr, row)?));
        if green && !running.is_empty() {
            let list: Vec<_> = running.iter().map(|n| format!("#{n}")).collect();
            return self.wait_reason(
                n,
                row,
                format!(
                    "batch checks passed; {} still runs on {}",
                    self.src.context,
                    list.join(", ")
                ),
            );
        }
        if self.staged_after(row).is_some() && (removal.is_some() || red) {
            return self.wait_reason(
                n,
                row,
                "waiting for predecessor settlement before handling a failed admission".into(),
            );
        }
        // A speculative failure may belong to a predecessor. Confirm once after promotion
        // before attributing a failed group to these sources.
        if row.get("stacked").is_some_and(Value::truthy) && reason == Some("failed_checks") && !red
        {
            let event = removal.unwrap().field("id")?;
            if row.get("confirm_removal").is_none() {
                self.change_record(lock, &with(row, "confirm_removal", event.clone())?)?;
                return Ok(true);
            }
            if row.get("confirm_removal") == Some(event) {
                if green {
                    return self.checked(refs, lock, row, &pr, None);
                }
                return self.wait_reason(
                    n,
                    row,
                    "waiting to confirm the failed group after promotion".into(),
                );
            }
        }
        if reason == Some("merge_conflict") && !red {
            if green {
                return self.checked(refs, lock, row, &pr, removal);
            }
            return self.wait_reason(
                n,
                row,
                "rechecking the existing batch after a native merge conflict".into(),
            );
        }
        if removal.is_some() || red {
            let reason = reason
                .filter(|r| *r != "merge_conflict")
                .unwrap_or("failed_checks");
            println!("Batch #{n} left admission: {reason}");
            log_round(row, now().ok().as_deref(), false);
            // A red PR status names the check that failed; a queue removal does not.
            let check = lost.as_ref().map(|(name, _)| name.as_str());
            if let Some(check) = check.filter(|c| *c != self.src.context) {
                println!("Batch #{n}: {check} failed.");
            }
            let trusted = lost.as_ref().map_or(trusted, |(_, status)| status.as_ref());
            if reason == "failed_checks" && m.len() > 1 {
                let (remove, pending, why, tests) =
                    self.blame(n, row, &m, trusted, None, remaining)?;
                println!("Batch #{n}: {why}");
                self.close_rejecting(
                    lock,
                    &split::counted(row, remove.len(), split::decided(&m, &pending)?)?,
                    &remove,
                    pending,
                    &remove,
                )?;
                self.return_to_authors(n, row, &remove, check, &tests)?;
            } else {
                let next = if reason == "failed_checks" {
                    split::counted(row, m.len(), m.len())?
                } else {
                    row.clone()
                };
                let reject = if reason == "failed_checks" {
                    &m[..]
                } else {
                    &[]
                };
                let tests: Vec<String> = if reason == "failed_checks" {
                    self.failed_reads(n, trusted, None).into_keys().collect()
                } else {
                    vec![]
                };
                self.close_rejecting(lock, &next, &m, remaining, reject)?;
                self.return_to_authors(n, row, reject, check, &tests)?;
            }
            return Ok(true);
        }
        if green {
            if merge == "UNSTABLE" {
                println!(
                    "Batch #{n} has a check that has not passed, which {} does not require.",
                    self.src.branch
                );
            }
            // One that was cut behind another batch keeps that mark after it takes the lead. By then it
            // is a batch like any other, and its own full test on the current target is enough.
            if self.staged_after(row).is_none() {
                if let Some(progress) = self.direct_batch(refs, lock, row, &pr, &m, &remaining)? {
                    return Ok(progress);
                }
            }
            return self.checked(refs, lock, row, &pr, None);
        }
        let forsaken = match self.staged_after(row) {
            None => self.forsaken(n, row, trusted.is_some())?,
            Some(_) => None,
        };
        if let Some(age) = forsaken {
            println!("Batch #{n}: nothing has happened to its checks for {} minutes and no run for it is left, but it has neither passed nor failed. Testing its PRs again.", age / 60);
            let mut pending = remaining;
            if row.get("isolating").is_some_and(Value::truthy) {
                pending.insert(0, rows(&m));
            }
            let plan = object([
                ("remove", rows(&[])),
                ("pending", Value::Array(pending)),
                ("silent", (direct::silences(row) + 1).into()),
            ]);
            self.change_record(lock, &with(row, "closing", plan)?)?;
            return Ok(true);
        }
        self.wait_reason(
            n,
            row,
            format!(
                "batch checks {}, GitHub merge state {merge}",
                status.unwrap_or("pending")
            ),
        )
    }
    /// Tells each source in `reject` that batch `n` failed with it and sends it back to its
    /// author: one comment naming the main commit, the failing check and the failing tests,
    /// and the `lit-returned` label. A new push takes the PR back (see `register`).
    fn return_to_authors(
        &self,
        n: u64,
        row: &Value,
        reject: &[Member],
        check: Option<&str>,
        tests: &[String],
    ) -> Result<()> {
        let base = row.field("base")?.string()?;
        for (source, head) in reject {
            let issue = format!("repos/{}/issues/{source}", self.src.repository);
            let body = returned_note(n, base, head, check, tests, self.notes);
            let sent = self
                .src
                .client
                .post(
                    &format!("{issue}/comments"),
                    object([("body", Value::String(body))]),
                )
                .and_then(|_| {
                    self.src.client.post(
                        &format!("{issue}/labels"),
                        object([("labels", Value::Array(vec![RETURNED.into()]))]),
                    )
                });
            if sent.is_ok() {
                println!("Returned #{source} to its author with the {RETURNED} label.");
            } else {
                println!("Could not return #{source} to its author; its rejection still holds.");
            }
        }
        Ok(())
    }
    /// How likely the flight in the air is to go red: one or more of its sources is red.
    fn flight_red(row: &Value) -> Result<f64> {
        let (r, t) = split::counts(row.get("red"))?;
        let n = members(row.field("members")?)?.len();
        Ok(1. - (1. - (r + 0.1) / (t + 5.)).powf(n as f64))
    }
    /// Flights that may stack behind the one in the air: 0 or 1. `auto` stacks only while the
    /// flight in the air is at most `STACK_RED_LIMIT` likely to go red; `plan` never cuts.
    fn stack_depth(&self, row: &Value) -> Result<usize> {
        Ok(match self.stack {
            Stack::Off | Stack::Plan => 0,
            Stack::One => 1,
            Stack::Auto => usize::from(Self::flight_red(row)? <= STACK_RED_LIMIT),
        })
    }
    /// What stacking does for the flight in the air; empty while `--stack-depth` is off or when it
    /// has nothing to say that is true.
    fn stacking_clause(&self, row: &Value, waiting: usize) -> Result<String> {
        if self.stack == Stack::Off {
            return Ok(String::new());
        }
        if row.get("isolating").is_some_and(Value::truthy)
            || !span(row, "remaining")?.is_empty()
            || waiting == 0
        {
            return Ok(String::new());
        }
        if self.stack != Stack::Plan && self.stack_depth(row)? == 0 {
            return Ok(format!(
                "; stacking holds at depth 0: this flight is {:.2} likely to go red (limit {STACK_RED_LIMIT:.2})",
                Self::flight_red(row)?
            ));
        }
        if self.group_seen.get() {
            return Ok(String::new());
        }
        let verb = if self.stack == Stack::Plan {
            "would stack"
        } else {
            "stacks"
        };
        Ok(format!(
            "; a ready PR {verb} behind it once GitHub assigns it a protected group"
        ))
    }
    /// Log-only stacking: says what depth 1 would have cut behind this flight, and when.
    fn plan_stack(&self, refs: &Refs, row: &Value, number: u64, current: &[Member]) -> Result<()> {
        if refs.contains_key(&format!("refs/heads/lit/parallel/{}", self.src.branch)) {
            return Ok(());
        }
        let fresh: Vec<String> = Self::pins(refs)
            .into_iter()
            .filter(|(n, _)| !current.iter().any(|(c, _)| c == n))
            .map(|(n, _)| format!("#{n}"))
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let age = string(row, "started")
            .and_then(|s| seconds(s, &now().ok()?).ok())
            .map_or("while it is in the air".to_owned(), |age| {
                format!("{age}s after it took off")
            });
        let tip: String = row.field("tip")?.string()?.chars().take(12).collect();
        println!(
            "Stack plan: would stack {} behind flight {tip} (#{number}), {age}; nothing was cut.",
            fresh.join(", ")
        );
        Ok(())
    }
    /// Says why no new batch leaves while one is in the air, and what is waiting for it.
    /// Count the occupied lane even if stacking has since been turned off.
    fn in_flight(&self, refs: &Refs, row: &Value, peer: Option<&Value>) -> Result<()> {
        let aboard = members(row.field("members")?)?;
        let tip: String = row.field("tip")?.string()?.chars().take(12).collect();
        let next = peer
            .and_then(|s| string(s, "tip"))
            .and_then(|t| t.get(..12));
        let taken = match peer {
            Some(s) if next.is_some() => members(s.field("members")?)?,
            _ => Vec::new(),
        };
        let waiting: Vec<String> = Self::pins(refs)
            .into_iter()
            .filter(|(n, _)| !aboard.iter().chain(&taken).any(|(a, _)| a == n))
            .map(|(n, _)| format!("#{n}"))
            .collect();
        let queue = match waiting.len() {
            0 => "nothing else is ready".to_owned(),
            1 => format!("1 ready PR waits for it ({})", waiting[0]),
            k => format!("{k} ready PRs wait for it ({})", waiting.join(", ")),
        };
        let stacked = peer.is_some_and(|s| s.get("successor_of").is_some());
        let (clause, detail) = match (next, taken.as_slice()) {
            (Some(next), [_, ..]) if stacked => (
                format!("; flight {next} is stacked behind it (depth 1 of 1)"),
                format!("lands with flight {tip}, behind it"),
            ),
            (Some(next), [(n, _)]) => (
                format!("; flight {next} is checking #{n} in parallel"),
                format!("#{n} in parallel"),
            ),
            (None, _)
                if !refs.contains_key(&format!("refs/heads/lit/parallel/{}", self.src.branch)) =>
            {
                (self.stacking_clause(row, waiting.len())?, String::new())
            }
            _ => {
                println!("Batch plan: no new batch while {tip} is in flight with {} aboard; ready count unavailable while the parallel lane is held.", aboard.len());
                return Ok(());
            }
        };
        println!(
            "Batch plan: no new batch while {tip} is in flight with {} aboard; {queue}{clause}.",
            aboard.len()
        );
        if self.board {
            if let Some(next) = next {
                println!(
                    "Flight board [{}] | flight {next} | {detail}",
                    self.src.branch
                );
            }
            let air = string(row, "started")
                .and_then(|s| seconds(s, &now().ok()?).ok())
                .map_or("in the air".to_owned(), |age| format!("in the air {age}s"));
            println!(
                "Flight board [{}] | flight {tip} | {} aboard | {air} | {} at the gate",
                self.src.branch,
                aboard.len(),
                waiting.len()
            );
        }
        Ok(())
    }
    /// The flight-board line for a landed batch and, with flight notes on, one short comment on
    /// each source. A comment that cannot be posted never fails a landing.
    pub(super) fn landed_notes(&self, flight: &str, row: &Value, m: &[Member], end: Option<&str>) {
        if !self.board && !self.notes {
            return;
        }
        let round = string(row, "started")
            .zip(end)
            .and_then(|(start, end)| seconds(start, end).ok())
            .filter(|n| *n >= 0);
        if self.board && end.is_some() {
            println!(
                "Flight board [{}] | {flight} | {} aboard | landed{}",
                self.src.branch,
                m.len(),
                round.map_or(String::new(), |t| format!(", {t}s from intake"))
            );
        }
        if !self.notes {
            return;
        }
        let note = landed_note(flight, self.src.branch, m.len() - 1, round);
        for (n, _) in m {
            let sent = self.src.client.post(
                &format!("repos/{}/issues/{n}/comments", self.src.repository),
                object([("body", Value::String(note.clone()))]),
            );
            if sent.is_ok() {
                println!("Told #{n} how its flight went.");
            }
        }
    }
    /// The open PRs that carry the label.
    pub(super) fn labelled(&self, label: &str) -> Result<Vec<u64>> {
        let rows = self.src.client.pages(&format!(
            "repos/{}/issues?state=open&labels={}&sort=created&direction=asc",
            self.src.repository,
            crate::propose::encode(label)
        ))?;
        let mut numbers = Vec::new();
        for row in rows {
            let number = row.field("number")?.number()?;
            if row.get("pull_request").is_some() {
                numbers.push(number);
            }
        }
        Ok(numbers)
    }
    /// Turns off GitHub's auto-merge on the labelled PRs that have it, and says so on each: lit
    /// lands them (`how`). True when there was one.
    pub(super) fn take_over(
        &self,
        numbers: &[u64],
        sources: &guard::Pulled,
        label: &str,
        how: &str,
    ) -> Result<bool> {
        let mut any = false;
        for n in numbers {
            let pr = &sources[n].0;
            if !pr.get("autoMergeRequest").is_some_and(Value::truthy)
                || pr.get("isInMergeQueue") != Some(&Value::Bool(false))
                || string(pr, "state") != Some("OPEN")
                || string(pr, "baseRefName") != Some(self.src.branch)
                || pr.get("isCrossRepository") != Some(&Value::Bool(false))
                || pr
                    .get("headRepository")
                    .and_then(|r| string(r, "nameWithOwner"))
                    != Some(self.src.repository)
            {
                continue;
            }
            self.src.query("mutation($pr:ID!){disablePullRequestAutoMerge(input:{pullRequestId:$pr}){clientMutationId}}",object([("pr",pr.field("id")?.clone())]))?;
            let note=format!("lit turned off auto-merge on this PR because it carries the \x60{label}\x60 label. {how} To merge it on its own instead, remove the label before turning auto-merge back on.");
            self.src.client.post(
                &format!("repos/{}/issues/{n}/comments", self.src.repository),
                object([("body", Value::String(note))]),
            )?;
            println!("Took over #{n}: turned off its auto-merge so lit can batch it.");
            any = true;
        }
        Ok(any)
    }
    pub(super) fn tick(&mut self, label: &str) -> Result<()> {
        let numbers = self.labelled(label)?;
        self.close_own_queue()?;
        self.release_unlabelled(&numbers, label)?;
        if numbers.is_empty() {
            println!("No open PRs carry the {} label.", repr(&label.into()));
        } else {
            let sources = self.src.pull_many(&numbers)?;
            self.take_over(
                &numbers,
                &sources,
                label,
                "lit will batch it with other ready PRs and merge it through the merge queue.",
            )?;
            if self.freshen {
                self.freshen(&numbers, &sources)?;
            }
            self.scout = true;
            self.pending.borrow_mut().clear();
            let registered = self.register(&numbers);
            self.scout = false;
            match registered {
                Ok(()) => (),
                Err(Error::Hold(reason)) => println!("Nothing new to pin: {reason}"),
                Err(e) => return Err(e),
            }
        }
        self.scan = Some((label.to_owned(), numbers.into_iter().collect()));
        let result = self.drain(false);
        self.scan = None;
        self.pending.borrow_mut().clear();
        result
    }
    /// Brings each labelled PR whose required check has not passed or failed at its head yet, and
    /// whose head lacks the branch's tip, up to date with the branch (GitHub's update-branch, a
    /// merge as the token's App). The check then starts over on the tree a direct landing would
    /// put on the branch, so a PR that goes green lands without being tested a second time. A
    /// pinned or sent-back head, a green or red one, and one GitHub will not update stay as they are.
    /// A check already running on such an update is left to finish: lit restarts a running check
    /// once per pushed revision, and a PR that goes green behind the branch is tested again in a batch.
    ///
    /// With `--direct-drift none` only one PR lands directly per tip of the branch, so an update pays
    /// only for a PR that could land alone: no batch is in the air, and no other labelled PR is still
    /// in the running (open, not a draft, on this branch and repository, not in conflict, not sent back,
    /// its required check not failed). The others are left: a batch tests them on the branch anyway.
    fn freshen(
        &mut self,
        numbers: &[u64],
        sources: &BTreeMap<u64, (Value, Option<String>)>,
    ) -> Result<()> {
        let refs = self.refs()?;
        let Some(target) = refs.get(&self.target).cloned() else {
            return Ok(());
        };
        let branch = self.src.branch;
        let mut pending = Vec::new();
        let mut running_for = 0;
        for n in numbers {
            let Some((pr, _)) = sources.get(n) else {
                continue;
            };
            let Some(head) = string(pr, "headRefOid").filter(|h| h.len() == 40) else {
                continue;
            };
            let status = self.src.trusted(pr, head).and_then(|s| string(s, "state"));
            if string(pr, "state") != Some("OPEN")
                || pr.get("isDraft") != Some(&Value::Bool(false))
                || string(pr, "baseRefName") != Some(branch)
                || pr.get("isCrossRepository") != Some(&Value::Bool(false))
                || pr
                    .get("headRepository")
                    .and_then(|r| string(r, "nameWithOwner"))
                    != Some(self.src.repository)
                || refs.get(&rejected(*n)).map(String::as_str) == Some(head)
                || status.is_some_and(|s| matches!(s, "FAILURE" | "ERROR"))
            {
                continue;
            }
            let dirty = string(pr, "mergeStateStatus") == Some("DIRTY");
            running_for += usize::from(!dirty);
            if refs.get(&pin(*n)).map(String::as_str) == Some(head) || status == Some("SUCCESS") {
                continue;
            }
            pending.push((n, head, dirty, status == Some("PENDING")));
        }
        // Check only pending, non-conflicting heads. If the bulk read fails, keep
        // updating the others and report failures separately as before.
        let heads: Vec<_> = pending
            .iter()
            .filter(|(_, _, dirty, _)| !dirty)
            .map(|(_, h, _, _)| *h)
            .collect();
        let current = if heads.len() > 1 {
            self.up_to_date(&target, &heads).ok()
        } else {
            None
        };
        let flight = match refs.get(&self.active) {
            Some(lock) if self.exact && running_for == 1 && !pending.is_empty() => {
                string(&self.state(lock)?, "tip").map(|t| t.chars().take(12).collect::<String>())
            }
            _ => None,
        };
        let shared = self.exact && running_for > 1;
        let mut left = Vec::new();
        for (n, head, dirty, running) in pending {
            if dirty {
                println!("Left #{n} behind {branch}: it conflicts with {branch}, so GitHub cannot update it.");
                continue;
            }
            let up_to_date = if let Some(current) = &current {
                current.contains(head)
            } else {
                if let Err(e) = self.fetch([target.as_str(), head]) {
                    println!("Could not read #{n} to bring it up to date with {branch}: {e}");
                    continue;
                }
                self.repo.ancestor(&target, head)?
            };
            if up_to_date {
                continue;
            }
            if running && self.is_update_from(head, &target)? {
                println!(
                    "Left #{n} behind {branch}: its {} is already running on an update from {branch}. It is tested again in a batch if it goes green behind.",
                    self.src.context
                );
                continue;
            }
            if shared || flight.is_some() {
                left.push(format!("#{n}"));
                continue;
            }
            let path = format!("repos/{}/pulls/{n}/update-branch", self.src.repository);
            match self
                .src
                .client
                .put(&path, object([("expected_head_sha", head.into())]))
            {
                Ok(_) => println!(
                    "Brought #{n} up to date with {branch} at {}: its {} now runs on the tree that would land.",
                    &target[..12],
                    self.src.context
                ),
                Err(e) => println!("Left #{n} behind {branch}: GitHub would not update it ({e})."),
            }
        }
        if !left.is_empty() {
            let named = left.join(", ");
            match &flight {
                Some(tip) => println!("Left {named} behind {branch}: batch {tip} is in the air, so it cannot land alone."),
                None if left.len() == 1 => println!("Left {named} behind {branch}: it shares a batch, which tests it on {branch}."),
                None => println!("Left {named} behind {branch}: they share a batch, which tests them on {branch}."),
            }
        }
        Ok(())
    }
    /// Whether a head is itself an update from the branch: a merge with a parent already on the tip.
    fn is_update_from(&self, head: &str, target: &str) -> Result<bool> {
        let parents = self
            .repo
            .text(&["rev-list", "--parents", "-n", "1", head], None)?;
        let parents: Vec<_> = parents.split_whitespace().skip(1).collect();
        if parents.len() < 2 {
            return Ok(false);
        }
        for parent in parents {
            if self.repo.ancestor(parent, target)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    /// Lets go of the pins of PRs that no longer carry the label: their readiness was withdrawn.
    /// Preserve named and older flights without a recorded label, and never
    /// withdraw a replacement head on the strength of the old flight.
    fn release_unlabelled(&mut self, labelled: &[u64], label: &str) -> Result<()> {
        if self.originals {
            return Ok(());
        }
        let refs = self.refs()?;
        let mut aboard = BTreeSet::new();
        let lanes = [
            self.active.clone(),
            format!("refs/heads/lit/parallel/{}", self.src.branch),
        ];
        for lane in &lanes {
            let Some(lock) = refs.get(lane) else {
                continue;
            };
            let record = self.state(lock)?;
            if record.get("originals").is_some() {
                return Ok(());
            }
            if let Some(m) = record.get("members") {
                let origin = string(&record, "ready_label");
                if origin.is_some_and(|prior| prior != label) {
                    return Err(hold("Resume the batch with its original readiness label"));
                }
                for (n, h) in members(m)? {
                    if origin.is_none() || refs.get(&pin(n)) != Some(&h) {
                        aboard.insert(n);
                    }
                }
            }
        }
        let labelled: BTreeSet<_> = labelled.iter().copied().collect();
        let gone: Vec<Member> = Self::pins(&refs)
            .into_iter()
            .filter(|(n, _)| !labelled.contains(n) && !aboard.contains(n))
            .collect();
        if gone.is_empty() {
            return Ok(());
        }
        self.push(
            gone.iter()
                .map(|(n, h)| (pin(*n), h.clone(), String::new()))
                .collect(),
        )?;
        for (n, h) in &gone {
            println!(
                "Released #{n} at {}: it no longer carries the {} label.",
                &h[..h.len().min(12)],
                repr(&label.into())
            );
        }
        Ok(())
    }
    pub(super) fn drain(&mut self, wait: bool) -> Result<()> {
        for attempt in 0..4 {
            match self.pass(wait) {
                Err(Error::Operation(e)) if attempt < 3 => {
                    println!("Re-reading the durable intake after a failed operation: {e}");
                    pause(1 << attempt);
                }
                result => return result,
            }
        }
        unreachable!()
    }
    fn start_parallel(
        &mut self,
        refs: &Refs,
        lock: &str,
        row: &Value,
        parallel: &str,
    ) -> Result<bool> {
        let active = members(row.field("members")?)?;
        let groups = span(row, "remaining")?
            .iter()
            .map(members)
            .collect::<Result<Vec<_>>>()?;
        let suspects: Vec<_> = active.iter().chain(groups.iter().flatten()).collect();
        let held: BTreeSet<_> = suspects.iter().map(|m| m.0).collect();
        let base = refs.get(&self.target).ok_or("Missing target branch")?;
        let rejected_heads: BTreeSet<_> = refs
            .iter()
            .filter(|(r, _)| {
                r.starts_with("refs/heads/lit/rejected/")
                    || r.starts_with("refs/heads/lit/prior-rejections/")
            })
            .map(|(_, h)| h.as_str())
            .collect();
        let roots: BTreeSet<_> = rejected_heads
            .iter()
            .copied()
            .chain(suspects.iter().map(|m| m.1.as_str()))
            .collect();
        self.fetch(std::iter::once(base.as_str()).chain(roots.iter().copied()))?;
        let mut ancestry = BTreeMap::new();
        let mut rejected = BTreeSet::new();
        for head in roots {
            let history: BTreeSet<String> = self
                .repo
                .text(&["rev-list", head, &format!("^{base}")], None)?
                .lines()
                .map(String::from)
                .collect();
            if rejected_heads.contains(head) {
                rejected.extend(history.iter().cloned());
            }
            ancestry.insert(head, history);
        }
        let pins = Self::pins(refs);
        // Try never-failed heads first, then an untested member of a waiting split.
        let candidates = pins
            .iter()
            .filter(|m| !held.contains(&m.0))
            .chain(groups.iter().flatten());
        for member in candidates {
            let (n, head) = member;
            if refs.get(&pin(*n)) != Some(head) || active.iter().any(|m| m.0 == *n) {
                continue;
            }
            self.fetch([base.as_str(), head.as_str()])?;
            let commits = self
                .repo
                .text(&["rev-list", head, &format!("^{base}")], None)?;
            let commits: BTreeSet<String> = commits.lines().map(String::from).collect();
            if !commits.is_disjoint(&rejected)
                || suspects
                    .iter()
                    .any(|m| m.0 != *n && !commits.is_disjoint(&ancestry[m.1.as_str()]))
            {
                continue;
            }
            let cut = Cut {
                limit: Some(1),
                why: "one independent source while the suspect rounds run".into(),
                boarding: false,
                sized: false,
            };
            let Some((base, tip)) =
                self.assemble(refs, Some(std::slice::from_ref(member)), &cut)?
            else {
                continue;
            };
            let primary = std::mem::replace(&mut self.active, parallel.to_owned());
            let kind = held
                .contains(n)
                .then_some(("isolated_sibling", Value::Bool(true)));
            let claimed = self.claim_edits(refs, &base, &tip, vec![], None, kind);
            self.active = primary;
            let mut edits = claimed?;
            let remaining = groups
                .iter()
                .filter_map(|g| {
                    let rest: Vec<_> = g.iter().filter(|m| *m != member).cloned().collect();
                    (!rest.is_empty()).then(|| rows(&rest))
                })
                .collect();
            let updated = with(row, "remaining", Value::Array(remaining))?;
            // Transfer ownership from the waiting split and reserve the companion atomically.
            edits.push((
                self.active.clone(),
                lock.into(),
                self.record(&updated, lock)?,
            ));
            self.push(edits)?;
            return Ok(true);
        }
        Ok(false)
    }
    /// The suspect groups without the members whose pin moved or was dropped (a new push, or
    /// readiness withdrawn). A member that left may be the cause that split the groups, so the
    /// rest then retry together, in rounds of at most the batch limit; a round that goes red
    /// is split again.
    fn prune(&self, refs: &Refs, groups: Vec<Value>, red: Option<&Value>) -> Result<Vec<Value>> {
        let mut left = Vec::new();
        let mut kept = Vec::new();
        for g in &groups {
            let (stay, gone): (Vec<Member>, Vec<Member>) = members(g)?
                .into_iter()
                .partition(|(n, h)| refs.get(&pin(*n)) == Some(h));
            left.extend(gone);
            if !stay.is_empty() {
                kept.push(rows(&stay));
            }
        }
        if left.is_empty() {
            return Ok(groups);
        }
        let pooled = split::pool(&kept, split::limit(self.limit, red)?)?;
        let names = |m: &[Member]| {
            m.iter()
                .map(|(n, _)| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let count: usize = pooled
            .iter()
            .map(|g| members(g).map_or(0, |m| m.len()))
            .sum();
        println!(
            "Suspect {} left isolation (new push or readiness withdrawn); the other {count} suspects retry together in {} round{}.",
            names(&left),
            pooled.len(),
            if pooled.len() == 1 { "" } else { "s" }
        );
        Ok(pooled)
    }
    fn staged_after<'a>(&self, row: &'a Value) -> Option<&'a Value> {
        row.get("successor_of")
            .filter(|_| self.active.starts_with("refs/heads/lit/parallel/"))
    }
    fn start_successor(
        &mut self,
        refs: &Refs,
        lock: &str,
        row: &Value,
        number: u64,
        current: &[Member],
    ) -> Result<bool> {
        let parallel = format!("refs/heads/lit/parallel/{}", self.src.branch);
        if self.active == parallel || refs.contains_key(&parallel) {
            return Ok(false);
        }
        let held: BTreeSet<_> = current.iter().map(|m| m.0).collect();
        let fresh: Vec<_> = Self::pins(refs)
            .into_iter()
            .filter(|m| !held.contains(&m.0))
            .collect();
        if fresh.is_empty() {
            return Ok(false);
        }
        let cut = Cut {
            limit: split::limit(self.limit, row.get("red"))?,
            why: format!(
                "stacked behind flight {} (#{number}) at depth 1; {}",
                &row.field("tip")?.string()?[..12],
                split::limit_note(self.limit, row.get("red"))?
            ),
            boarding: false,
            sized: false,
        };
        let Some((base, tip)) = self.assemble(refs, Some(&fresh), &cut)? else {
            return Ok(false);
        };
        let previous = object([
            ("headRefOid", row.field("tip")?.clone()),
            ("number", number.into()),
        ]);
        let primary = std::mem::replace(&mut self.active, parallel);
        let claimed = self.claim_edits(
            refs,
            &base,
            &tip,
            vec![],
            None,
            Some(("successor_of", previous)),
        );
        self.active = primary;
        let mut edits = claimed?;
        // A new version of the primary record makes its lease participate in the same push.
        edits.push((self.active.clone(), lock.into(), self.record(row, lock)?));
        self.push(edits)?;
        println!("Prepared batch {} behind native PR #{number}.", &tip[..12]);
        if self.board {
            let ahead: String = row.field("tip")?.string()?.chars().take(12).collect();
            println!(
                "Flight board [{}] | flight {} | lands with flight {ahead}, behind it (depth 1)",
                self.src.branch,
                &tip[..12]
            );
        }
        Ok(true)
    }
    fn advance_parallel(
        &mut self,
        refs: &Refs,
        parallel: &str,
        lock: &str,
        primary_lock: &str,
        row: &Value,
    ) -> Result<bool> {
        let candidate = self.state(lock)?;
        if candidate.get("members").is_none() && span(&candidate, "remaining")?.is_empty() {
            // Up to v0.1.28 a landing could leave its red counts here. The lane is empty.
            self.push(vec![(parallel.into(), lock.into(), String::new())])?;
            return Ok(true);
        }
        if candidate.get("successor_of").is_some() && string(row, "tip").is_none() {
            let mut promoted = candidate;
            let pending = span(row, "remaining")?;
            if !pending.is_empty() {
                promoted = with(&promoted, "fresh", Value::Bool(true))?;
                let pending = Value::Array(pending);
                if let Some(closing) = promoted.get("closing") {
                    promoted = with(
                        &promoted,
                        "closing",
                        with(closing, "pending", pending.clone())?,
                    )?;
                }
                promoted = with(&promoted, "remaining", pending)?;
            }
            if let Some(red) = row.get("red") {
                promoted = with(&promoted, "red", red.clone())?;
            }
            self.push(vec![
                (
                    self.active.clone(),
                    primary_lock.into(),
                    self.record(&promoted, lock)?,
                ),
                (parallel.into(), lock.into(), String::new()),
            ])?;
            return Ok(true);
        }
        if (candidate.get("successor_of").is_none()
            && members(candidate.field("members")?)?.len() != 1)
            || !span(&candidate, "remaining")?.is_empty()
        {
            return Err(hold("Invalid parallel singleton record"));
        }
        *self.peer.borrow_mut() = Some(row.clone());
        let primary = std::mem::replace(&mut self.active, parallel.to_owned());
        let limit = std::mem::replace(&mut self.limit, Limit::Fixed(1));
        let result = self.advance(refs, lock, &candidate);
        self.limit = limit;
        self.active = primary;
        *self.peer.borrow_mut() = None;
        result
    }
    /// The reverse of start_parallel: a fresh round must also be independent
    /// of the singleton already checking. Compare only history outside the target.
    fn independent_fresh(&self, refs: &Refs, peer: &str, fresh: &mut Vec<Member>) -> Result<()> {
        let base = refs.get(&self.target).ok_or("Missing target branch")?;
        self.fetch(
            [base.as_str(), peer]
                .into_iter()
                .chain(fresh.iter().map(|m| m.1.as_str())),
        )?;
        let exclude = format!("^{base}");
        let owned = self.repo.text(&["rev-list", peer, &exclude], None)?;
        let mut shared: BTreeSet<_> = owned.lines().collect();
        if !shared.is_empty() {
            // Walk every candidate together, parents first. Mark descendants of
            // any shared commit, including siblings and second-parent merges.
            let heads = fresh
                .iter()
                .map(|m| m.1.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let history = self.repo.text(
                &[
                    "rev-list",
                    "--parents",
                    "--topo-order",
                    "--reverse",
                    &exclude,
                    "--stdin",
                ],
                Some(format!("{heads}\n").as_bytes()),
            )?;
            for row in history.lines() {
                let mut fields = row.split_whitespace();
                let head = fields.next().ok_or("Invalid ancestry row")?;
                if fields.any(|parent| shared.contains(parent)) {
                    shared.insert(head);
                }
            }
            fresh.retain(|(_, h)| !shared.contains(h.as_str()));
        }
        fresh.retain(|(_, h)| h != peer);
        Ok(())
    }

    fn pass(&mut self, wait: bool) -> Result<()> {
        loop {
            let refs = self.refs()?;
            let lock = refs.get(&self.active).map_or("", String::as_str);
            let row = if lock.is_empty() {
                Value::Object(Map::new())
            } else {
                self.state(lock)?
            };
            let tip = string(&row, "tip");
            let parallel = format!("refs/heads/lit/parallel/{}", self.src.branch);
            let companion = refs.get(&parallel);
            if self.originals && companion.is_some() {
                return Err(hold("A parallel wrapper is active. Withdraw its admission before submitting originals."));
            }
            let mut peer_error = None;
            if let Some(other) = companion {
                match self.advance_parallel(&refs, &parallel, other, lock, &row) {
                    Ok(true) => continue,
                    Ok(false) => (),
                    // The primary may share the very target that moved.
                    Err(e @ Error::UncertainPush) => return Err(e),
                    Err(e) => {
                        println!("Parallel lane held: {e}");
                        peer_error = Some(e);
                    }
                }
            }
            if self.originals && tip.is_some() && !row.get("individual").is_some_and(Value::truthy)
            {
                return Err(hold("An older wrapper is active. Withdraw its admission before submitting originals."));
            }
            if row.get("originals").is_some() || (self.originals && tip.is_none()) {
                match self.originals(&refs, lock, &row)? {
                    Step::Idle => return Ok(()),
                    Step::Changed => continue,
                    Step::Waiting if !wait => {
                        println!(
                            "Original PRs are still in GitHub's queue; the next pass resumes."
                        );
                        return Ok(());
                    }
                    Step::Waiting => pause(2),
                }
            } else if let Some(tip) = tip {
                *self.peer.borrow_mut() = companion.and_then(|other| self.state(other).ok());
                let advanced = self.advance(&refs, lock, &row);
                let peer = self.peer.take();
                if !advanced? {
                    // A protected group already rules out moving the branch this pass.
                    // Without a group here, overtake still checks again before pushing.
                    if companion.is_none()
                        && !self.group_seen.get()
                        && self.overtake(&refs, lock, &row)?
                    {
                        continue;
                    }
                    if companion.is_none()
                        && row.get("isolating").is_some_and(Value::truthy)
                        && match self.start_parallel(&refs, lock, &row, &parallel) {
                            Ok(progress) => progress,
                            Err(Error::Hold(why)) => {
                                println!("Parallel lane held: {why}");
                                false
                            }
                            Err(e) => return Err(e),
                        }
                    {
                        continue;
                    }
                    if !wait {
                        self.in_flight(&refs, &row, peer.as_ref())?;
                        println!(
                            "Batch {} is still being checked; the next pass resumes.",
                            &tip[..12]
                        );
                        return Ok(());
                    }
                    pause(30);
                }
            } else {
                if companion.is_none() && self.overtake(&refs, lock, &row)? {
                    continue;
                }
                let all = self.prune(&refs, span(&row, "remaining")?, row.get("red"))?;
                // Decide after pruning. If the last suspect left, an unrestricted
                // cut would claim the parallel PR a second time.
                if companion.is_some() && all.is_empty() {
                    if !wait {
                        return Ok(());
                    }
                    if let Some(e) = peer_error {
                        return Err(e);
                    }
                    pause(2);
                    continue;
                }
                let first = all.first().map(members).transpose()?;
                let rest: Vec<Value> = all.iter().skip(1).cloned().collect();
                let turn = first.is_some() && !row.get("after_fresh").is_some_and(Value::truthy);
                // The PR in the parallel lane is taken. One that lit cannot read could be any.
                let taken = match companion {
                    None => Some(vec![]),
                    Some(other) => self.state(other).ok().and_then(|other| {
                        string(&other, "tip")?;
                        let aboard = other.get("members")?;
                        members(aboard).ok().filter(|m| m.len() == 1)
                    }),
                };
                if let Some(taken) = taken.filter(|_| turn) {
                    // Alternate: a ready PR that never failed goes before the next suspect group.
                    let mut suspects: BTreeSet<_> = taken.iter().map(|m| m.0).collect();
                    for g in &all {
                        suspects.extend(members(g)?.into_iter().map(|(n, _)| n));
                    }
                    let mut fresh = Self::pins(&refs)
                        .into_iter()
                        .filter(|(n, _)| !suspects.contains(n))
                        .collect::<Vec<_>>();
                    if let Some((_, head)) = taken.first().filter(|_| !fresh.is_empty()) {
                        if let Err(e) = self.independent_fresh(&refs, head, &mut fresh) {
                            println!("Fresh round held: {e}");
                            fresh.clear();
                        }
                    }
                    if !fresh.is_empty() {
                        let cut = Cut {
                            limit: split::limit(self.limit, row.get("red"))?,
                            why: split::limit_note(self.limit, row.get("red"))?,
                            boarding: false,
                            sized: true,
                        };
                        if let Some((base, tip)) = self.assemble(&refs, Some(&fresh), &cut)? {
                            self.push(self.claim_edits(
                                &refs,
                                &base,
                                &tip,
                                all,
                                Some(&row),
                                Some(("fresh", Value::Bool(true))),
                            )?)?;
                            continue;
                        }
                    }
                }
                let cut = if first.is_some() {
                    Cut {
                        limit: None,
                        why: "re-testing a suspect group".into(),
                        boarding: false,
                        sized: false,
                    }
                } else {
                    Cut {
                        limit: split::limit(self.limit, row.get("red"))?,
                        why: split::limit_note(self.limit, row.get("red"))?,
                        boarding: true,
                        sized: true,
                    }
                };
                if let Some((base, tip)) = self.assemble(&refs, first.as_deref(), &cut)? {
                    let kind = first.as_ref().map(|_| ("isolating", Value::Bool(true)));
                    self.push(self.claim_edits(&refs, &base, &tip, rest, Some(&row), kind)?)?;
                } else if first.is_some() {
                    self.finish(&refs, lock, &row, &[], rest)?;
                } else if self.boarding_hold.replace(false) {
                    return Ok(());
                } else {
                    println!("No eligible source requests remain.");
                    return Ok(());
                }
            }
        }
    }
}

/// The label lit puts on a PR it sends back, and takes off when a new push readmits it.
pub(super) const RETURNED: &str = "lit-returned";
const NAMED_TESTS: usize = 10;

/// The comment that sends a failed source back to its author.
pub(super) fn returned_note(
    batch: u64,
    base: &str,
    head: &str,
    check: Option<&str>,
    tests: &[String],
    flight: bool,
) -> String {
    let check = check.map_or_else(
        || "a required check; see the batch's checks".to_owned(),
        |c| format!("`{c}`"),
    );
    let tests = if tests.is_empty() {
        "lit found no test receipts; see the batch's checks".to_owned()
    } else {
        let mut named = tests
            .iter()
            .take(NAMED_TESTS)
            .map(|t| format!("`{t}`"))
            .collect::<Vec<_>>()
            .join(", ");
        if tests.len() > NAMED_TESTS {
            named.push_str(&format!(" and {} more", tests.len() - NAMED_TESTS));
        }
        named
    };
    let go_around = if flight {
        format!("Go-around: batch #{batch} could not land with this PR aboard, so it is circling back to you. Nothing is lost; the details below say what failed and what to fix.

")
    } else {
        String::new()
    };
    format!(
        "{go_around}lit sent this PR back. Batch #{batch} failed with this PR in it, and lit keeps this head out of its batches until you push a fix.\n\n\
         - Main commit it failed against: `{base}`\n\
         - This PR's head: `{head}`\n\
         - Failed check: {check}\n\
         - Failing tests: {tests}\n\n\
         Push a fix to this branch and lit takes the PR back on its next pass and removes the `{RETURNED}` label.\n"
    )
}

/// Seconds up to two minutes, minutes and seconds above.
fn duration(seconds: i64) -> String {
    if seconds <= 120 {
        format!("{seconds}s")
    } else {
        format!("{} min {} s", seconds / 60, seconds % 60)
    }
}

/// The note a source gets when its flight lands. `others` counts the other PRs aboard and never
/// names them: a PR number in a comment links the PR it names.
pub(super) fn landed_note(
    flight: &str,
    branch: &str,
    others: usize,
    from_intake: Option<i64>,
) -> String {
    let crew = match others {
        0 => "flying solo".to_owned(),
        1 => "with 1 other PR".to_owned(),
        k => format!("with {k} other PRs"),
    };
    let mut note = format!("Wheels down. {flight} landed on `{branch}` {crew}.");
    if let Some(t) = from_intake {
        note.push_str(&format!("\n\nIntake to landed: {}.", duration(t)));
    }
    note + "\n"
}

/// Counts pauses: refs read before one are read again after it.
pub(super) static PAUSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Counts lit's own pushes: PR reads (which carry the ready pins) made before one are read again.
pub(super) static PUSHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// What lit has changed or waited through so far: a read is reused only while this is the same.
pub(super) fn generation() -> guard::Generation {
    use std::sync::atomic::Ordering::SeqCst;
    (
        crate::github::writes(),
        PAUSES.load(SeqCst),
        PUSHES.load(SeqCst),
    )
}

pub(super) fn pause(seconds: u64) {
    PAUSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if crate::parity::epoch().is_none() {
        std::thread::sleep(Duration::from_secs(seconds));
    }
}

/// An empty page can save a round trip only while waiting. Always read the
/// actual event before acting on a completed check or a possible removal.
fn waiting_without_removal(pr: &Value, status: Option<&str>) -> bool {
    let nodes = pr.get("lastRemoval").and_then(|page| page.get("nodes"));
    matches!(status, None | Some("PENDING"))
        && matches!(nodes, Some(Value::Array(items)) if items.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_an_empty_removal_page_can_shortcut_a_pending_check() {
        let empty = crate::json::parse(r#"{"lastRemoval":{"nodes":[]}}"#).unwrap();
        assert!(waiting_without_removal(&empty, None));
        assert!(waiting_without_removal(&empty, Some("PENDING")));
        for status in ["SUCCESS", "ERROR", "FAILURE", "UNKNOWN"] {
            assert!(!waiting_without_removal(&empty, Some(status)));
        }
        for body in [
            "{}",
            r#"{"lastRemoval":null}"#,
            r#"{"lastRemoval":{}}"#,
            r#"{"lastRemoval":{"nodes":null}}"#,
            r#"{"lastRemoval":{"nodes":[null]}}"#,
            r#"{"lastRemoval":{"nodes":[{"__typename":"RemovedFromMergeQueueEvent"}]}}"#,
        ] {
            let pr = crate::json::parse(body).unwrap();
            assert!(!waiting_without_removal(&pr, Some("PENDING")), "{body}");
        }
    }

    fn flight(sources: usize, red: Option<[f64; 2]>) -> Value {
        let h = "a".repeat(40);
        let rows: Vec<String> = (1..=sources).map(|n| format!("[{n},\"{h}\"]")).collect();
        let red = red.map_or(String::new(), |[r, t]| format!(",\"red\":[{r},{t}]"));
        crate::json::parse(&format!("{{\"members\":[{}]{red}}}", rows.join(","))).unwrap()
    }
    #[test]
    fn auto_stacks_only_while_the_flight_in_the_air_is_unlikely_to_go_red() {
        // Prior red share 0.02: one source is 2% likely red, 12 are 22%, 13 are 23%, 15 are 26%.
        let red = |n, r| Intake::flight_red(&flight(n, r)).unwrap();
        assert!((red(1, None) - 0.02).abs() < 1e-9);
        assert!(red(12, None) <= STACK_RED_LIMIT && red(14, None) <= STACK_RED_LIMIT);
        assert!(red(15, None) > STACK_RED_LIMIT);
        // The same batch size is on both sides of the limit as the recent red share moves.
        assert!(red(3, Some([1., 10.])) <= STACK_RED_LIMIT);
        assert!(red(3, Some([3., 10.])) > STACK_RED_LIMIT);
        assert!(red(32, None) > STACK_RED_LIMIT);
    }
    #[test]
    fn the_note_names_the_main_commit_check_and_tests() {
        let (base, head) = ("b".repeat(40), "a".repeat(40));
        let tests: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
        let note = returned_note(5, &base, &head, Some("suite"), &tests, false);
        assert!(note.starts_with("lit sent this PR back. Batch #5 failed with this PR in it, and lit keeps this head out of its batches until you push a fix.\n\n"));
        assert!(note.contains(&format!("- Main commit it failed against: `{base}`\n")));
        assert!(note.contains(&format!("- This PR's head: `{head}`\n")));
        assert!(note.contains("- Failed check: `suite`\n"));
        assert!(note.contains("`t9` and 2 more\n"));
        assert!(!note.contains("`t10`"));
        assert!(note.ends_with("removes the `lit-returned` label.\n"));
        let bare = returned_note(5, &base, &head, None, &[], false);
        assert!(bare.contains("- Failed check: a required check; see the batch's checks\n"));
        assert!(
            bare.contains("- Failing tests: lit found no test receipts; see the batch's checks\n")
        );
    }
    #[test]
    fn a_go_around_opens_the_note_and_changes_nothing_after_it() {
        let (base, head) = ("b".repeat(40), "a".repeat(40));
        let tests = vec!["t1".to_owned()];
        let plain = returned_note(5, &base, &head, Some("suite"), &tests, false);
        let board = returned_note(5, &base, &head, Some("suite"), &tests, true);
        assert!(board.starts_with("Go-around: batch #5 could not land with this PR aboard"));
        assert!(board.ends_with(&plain));
        assert!(plain.starts_with("lit sent this PR back."));
        assert!(board.contains("- Failed check: `suite`\n- Failing tests: `t1`\n"));
    }
    #[test]
    fn a_landing_note_counts_the_crew_and_leads_with_intake_to_landed() {
        assert_eq!(
            landed_note("Batch #12", "main", 31, Some(140)),
            "Wheels down. Batch #12 landed on `main` with 31 other PRs.\n\nIntake to landed: 2 min 20 s.\n"
        );
        assert!(landed_note("Batch #12", "main", 1, Some(120)).contains("with 1 other PR."));
        assert!(landed_note("Batch #12", "main", 1, Some(120)).contains("Intake to landed: 120s."));
        assert!(landed_note("Batch abc", "main", 0, None).ends_with("flying solo.\n"));
        // Only the batch PR is named, so a note never links the other sources.
        assert_eq!(
            landed_note("Batch #12", "main", 31, None)
                .matches('#')
                .count(),
            1
        );
    }
}
