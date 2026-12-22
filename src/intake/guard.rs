//! Re-read reviews, source pins, and trusted checks before admitting a reconstructed merge.
use super::*;
/// A pending status older than this (seconds) is stuck, not close.
const PENDING_FRESH: i64 = 3600;
/// Right after the branch moves, GitHub answers UNKNOWN for open PRs while it recomputes whether
/// they can merge. Such a PR is read again up to this many times, this many seconds apart.
const SETTLE_READS: usize = 6;
const SETTLE_PAUSE: u64 = 5;
pub(super) const SOURCE_BATCH: usize = 25;
pub(super) const PREFIX: &str = "codex/ci/lit-v1/";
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
pub(super) struct Sources<'a> {
    pub client: &'a Client,
    pub repository: &'a str,
    pub branch: &'a str,
    pub context: &'a str,
    /// PR reads from this pass, kept while nothing lit does could change them (see `generation`).
    pub seen: RefCell<Option<(Generation, Pulled)>>,
}
/// Each PR read, with its ready pin.
pub(super) type Pulled = BTreeMap<u64, (Value, Option<String>)>;
pub(super) type Generation = (u64, u64, u64);
impl Sources<'_> {
    pub fn query(&self, q: &str, vars: Value) -> Result<Value> {
        let data = self
            .client
            .graphql(q, vars)?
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
        let now = super::coordinator::generation();
        let sources = self.read_many(numbers, "")?;
        // A fresh verification may be the first read after a push. The direct
        // status and the required status should use the same fresh observation.
        let mut seen = self.seen.borrow_mut();
        match seen.as_mut() {
            Some((at, prs)) if *at == now => prs.extend(sources.clone()),
            _ => *seen = Some((now, sources.clone())),
        }
        Ok(sources)
    }
    /// Read the active batch PR and its latest removal together. Never reuse
    /// this observation across polls or add a timeline lookup to source PRs.
    pub fn pull_batch(&self, n: u64) -> Result<Value> {
        const HISTORY: &str = " lastRemoval:timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename}}";
        self.read_many(&[n], HISTORY)?
            .remove(&n)
            .map(|(pr, _)| pr)
            .ok_or_else(|| "Missing batch PR".into())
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
        for group in numbers.chunks(SOURCE_BATCH) {
            let fields = group.iter().map(|n| {
                format!(
                    "p{n}:pullRequest(number:{n}){{...LitSource{extra}}} r{n}:ref(qualifiedName:\"{}\"){{target{{oid}}}}",
                    pin(*n)
                )
            }).collect::<Vec<_>>().join(" ");
            let q=format!("query($owner:String!,$repo:String!){{repository(owner:$owner,name:$repo){{{fields}}}}} {}",include_str!("source.graphql").trim_end());
            let data = self.query(&q, object([("owner", owner.into()), ("repo", name.into())]))?;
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
                }
                let r = found.field(&format!("r{n}"))?;
                let pin = if r.truthy() {
                    Some(r.field("target")?.field("oid")?.string()?.to_owned())
                } else {
                    None
                };
                sources.insert(n, (pr, pin));
            }
        }
        Ok(sources)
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
            .find(|s| {
                string(s, "context") == Some(context)
                    && s.get("creator").and_then(|c| string(c, "login")) == Some("github-actions")
                    && string(s, "targetUrl")
                        .and_then(|u| run_id(self.repository, u))
                        .is_some()
            })
    }
    pub fn eligibility(&self, pr: &Value, head: &str) -> Result<Option<String>> {
        let reason = if !pr.truthy()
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
        } else if pr.field("headRefName")?.string()?.starts_with(PREFIX)
            || pr.field("headRefName")?.string()?.starts_with("lit/")
            || string(pr, "headRefOid") != Some(head)
        {
            "source revision changed or is an intake branch"
        } else if pr.field("unresolvedReview")?.boolean()? {
            "source has unresolved review threads"
        } else if pr.field("isInMergeQueue")?.boolean()? || pr.field("autoMergeRequest")?.truthy() {
            "source already has an individual merge request"
        } else if !approved(pr)? || string(pr, "mergeStateStatus") != Some("CLEAN") {
            return Ok(Some(format!(
                "source review or branch requirements are incomplete ({})",
                pr.field("mergeStateStatus")?.string()?
            )));
        } else if self.trusted(pr, head).and_then(|s| string(s, "state")) != Some("SUCCESS") {
            "required status is missing or unsuccessful on the pinned commit"
        } else {
            return Ok(None);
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
                .filter(|(_, (pr, _))| {
                    string(pr, "state") == Some("OPEN")
                        && pr.get("isDraft") == Some(&Value::Bool(false))
                        && string(pr, "mergeStateStatus") == Some("UNKNOWN")
                        && string(pr, "headRefOid")
                            .and_then(|head| self.trusted(pr, head))
                            .and_then(|s| string(s, "state"))
                            == Some("SUCCESS")
                })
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
    pub fn verify(&self, members: &[Member]) -> Result<Value> {
        if members.is_empty() {
            return Err(hold("A batch needs at least one pinned source"));
        }
        let sources = self.pull_fresh(&members.iter().map(|(n, _)| *n).collect::<Vec<_>>())?;
        let mut times = Map::new();
        for (n, head) in members {
            let (pr, pin) = &sources[n];
            if pin.as_ref() != Some(head) {
                return Err(hold(format!("#{n} readiness was withdrawn or replaced")));
            }
            if let Some(reason) = self.eligibility(pr, head)? {
                return Err(hold(format!("#{n}: {reason}")));
            }
            times.insert(
                n.to_string(),
                self.trusted(pr, head).unwrap().field("createdAt")?.clone(),
            );
        }
        Ok(Value::Object(times))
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
mod tests {
    use super::*;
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
