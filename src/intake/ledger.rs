use super::*;
use guard::{batch_name, manifest, pin, rejected};

fn compact(v: &Value, order: &[String]) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort_by_key(|k| order.iter().position(|s| s == *k).unwrap_or(usize::MAX));
            let green: Vec<_> = v
                .get("members")
                .and_then(|v| members(v).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|(n, _)| n.to_string())
                .collect();
            let entries = keys
                .iter()
                .map(|k| {
                    let inner = match k.as_str() {
                        "source_green_at" => green.clone(),
                        "closing" => vec!["remove".into(), "pending".into(), "reject".into()],
                        "conflict_retry" => vec!["event".into(), "boundary".into()],
                        _ => vec![],
                    };
                    format!(
                        "{}:{}",
                        json::canonical(&Value::String((**k).clone())),
                        compact(&m[*k], &inner)
                    )
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", entries.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter()
                .map(|v| compact(v, &[]))
                .collect::<Vec<_>>()
                .join(",")
        ),
        v => json::canonical(v),
    }
}
impl Intake<'_> {
    pub(super) fn refs(&self) -> Result<Refs> {
        let now = coordinator::generation();
        if let Some((seen, refs)) = self.refs_seen.borrow().as_ref() {
            if *seen == now {
                return Ok(refs.clone());
            }
        }
        let refs = self.list_refs()?;
        *self.refs_seen.borrow_mut() = Some((now, refs.clone()));
        Ok(refs)
    }
    fn list_refs(&self) -> Result<Refs> {
        let text = self.repo.text(
            &[
                "ls-remote",
                "--heads",
                &self.url,
                &self.target,
                &self.active,
                &format!("refs/heads/lit/parallel/{}", self.src.branch),
                &format!("refs/heads/lit/train/{}", self.src.branch),
                "refs/heads/lit/ready/*",
                "refs/heads/lit/rejected/*",
                "refs/heads/lit/prior-rejections/*",
            ],
            None,
        )?;
        text.lines()
            .map(|l| {
                let (oid, r) = l.split_once('\t').ok_or("Invalid Git reference")?;
                if !guard::oid(oid) {
                    return Err("Invalid Git reference".into());
                }
                Ok((r.into(), oid.into()))
            })
            .collect()
    }
    pub(super) fn push_args(&self, edits: &[Edit]) -> Vec<String> {
        // Whatever the push's outcome, the remote may have changed: read the refs again next time.
        self.refs_seen.borrow_mut().take();
        coordinator::PUSHES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut args = vec!["push".to_owned(), "--atomic".to_owned()];
        for (r, old, _) in edits {
            args.push(format!("--force-with-lease={r}:{old}"));
        }
        args.push(self.url.clone());
        args.extend(edits.iter().map(|(r, _, new)| format!("{new}:{r}")));
        args
    }
    pub(super) fn push(&self, edits: Vec<Edit>) -> Result<()> {
        let args = self.push_args(&edits);
        self.repo
            .bytes(&args.iter().map(String::as_str).collect::<Vec<_>>(), None)?;
        Ok(())
    }
    pub(super) fn fetch<'a>(&self, heads: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let mut seen = BTreeSet::new();
        let heads: Vec<_> = heads.into_iter().filter(|h| seen.insert(*h)).collect();
        if heads.is_empty() {
            return Ok(());
        }
        if heads.iter().any(|h| !guard::oid(h)) {
            return Err(hold("Expected full commit IDs from GitHub"));
        }
        let raw = self.repo.text(
            &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(format!("{}\n", heads.join("\n")).as_bytes()),
        )?;
        let body: Vec<_> = raw.lines().collect();
        if body.len() != heads.len() {
            return Err(hold("Incomplete Git object check"));
        }
        let mut missing = Vec::new();
        for (id, row) in heads.iter().copied().zip(body) {
            if row == format!("{id} missing") {
                missing.push(id);
            } else if row != format!("{id} commit") {
                return Err(hold("Unexpected Git object in source commit set"));
            }
        }
        if !missing.is_empty() {
            self.repo.bytes(
                &[
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--stdin",
                    &self.url,
                ],
                Some(format!("{}\n", missing.join("\n")).as_bytes()),
            )?;
        }
        // Only a speed-up: a stale lock left by a killed job must not stop the pass.
        let _ = self.repo.keep_haves(&heads);
        Ok(())
    }
    /// Fetch once and find the heads containing the target in one history walk.
    /// Excluding the target removes its ancestors, and --ancestry-path filters
    /// out the side branches that don't contain it. Include equality explicitly.
    pub(super) fn up_to_date<'a>(
        &self,
        target: &str,
        heads: &[&'a str],
    ) -> Result<BTreeSet<&'a str>> {
        self.fetch(std::iter::once(target).chain(heads.iter().copied()))?;
        if let [head] = heads {
            return Ok(self
                .repo
                .ancestor(target, head)?
                .then_some(*head)
                .into_iter()
                .collect());
        }
        let input = format!("{}\n", heads.join("\n"));
        let history = self.repo.text(
            &[
                "rev-list",
                "--ancestry-path",
                &format!("^{target}"),
                "--stdin",
            ],
            Some(input.as_bytes()),
        )?;
        let descendants: BTreeSet<_> = history.lines().collect();
        Ok(heads
            .iter()
            .copied()
            .filter(|h| *h == target || descendants.contains(h))
            .collect())
    }

    pub(super) fn record(&self, value: &Value, parent: &str) -> Result<String> {
        let tree = self
            .repo
            .text(&["rev-parse", &format!("{parent}^{{tree}}")], None)?;
        let ordered = [
            "base",
            "tip",
            "members",
            "remaining",
            "started",
            "source_green_at",
            "ready_label",
            "originals",
            "individual",
            "red",
            "conflict_retry",
            "closing",
        ]
        .map(str::to_owned);
        Ok(self.repo.text(
            &[
                "-c",
                "user.name=lit",
                "-c",
                "user.email=batch@localhost",
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                &compact(value, &ordered),
            ],
            None,
        )?)
    }
    pub(super) fn state(&mut self, lock: &str) -> Result<Value> {
        self.fetch([lock])?;
        let record = json::parse(&self.repo.text(&["show", "-s", "--format=%B", lock], None)?)?;
        if let Some(tip) = string(&record, "tip") {
            let base = record.field("base")?.string()?;
            // A tick inspects both lanes for withdrawn pins, then advances both.
            // Reuse only the graph walk. Each lock still has to match its manifest.
            if let Some(i) = self
                .verified
                .iter()
                .position(|(b, t, _)| b == base && t == tip)
            {
                self.verified.swap(0, i);
            } else {
                let graph = manifest(&self.repo, &batch_name(base, tip), tip, base)?;
                self.verified.truncate(1);
                self.verified.insert(0, (base.into(), tip.into(), graph));
            }
            if self.verified[0].2 != members(record.field("members")?)? {
                return Err(hold(
                    "Stored source list disagrees with the batch commit graph",
                ));
            }
        }
        Ok(record)
    }
    fn retain_rejection(&self, refs: &Refs, edits: &mut Vec<Edit>, old: &str) -> Result<()> {
        let history = format!("refs/heads/lit/prior-rejections/{old}");
        if refs.contains_key(&history) || edits.iter().any(|(r, _, _)| r == &history) {
            return Ok(());
        }
        let base = refs.get(&self.target).ok_or("Missing target branch")?;
        self.fetch([base.as_str(), old])?;
        if !self.repo.ancestor(old, base)? {
            edits.push((history, String::new(), old.into()));
        }
        Ok(())
    }
    pub(super) fn register(&self, numbers: &[u64]) -> Result<()> {
        let sources = self.src.settle(self.src.pull_many(numbers)?)?;
        // Read after any waiting above, so the leases are no older than they need to be.
        let refs = self.refs()?;
        let mut edits = Vec::new();
        let mut admitted = 0;
        let mut returned = Vec::new();
        let mut seen = BTreeSet::new();
        for n in numbers.iter().filter(|n| seen.insert(**n)) {
            let pr = &sources[n].0;
            let head = string(pr, "headRefOid").unwrap_or("");
            if let Some(why) = self.src.eligibility(pr, head)? {
                // A head lit already sent back is never close; test that first.
                let fresh = refs.get(&rejected(*n)).map(String::as_str) != Some(head);
                if fresh && self.src.boards(pr, head, &why)? {
                    println!("#{n} boards while {} still runs on it.", self.src.context);
                } else {
                    println!("Hold #{n}: {why}");
                    if self.scout && fresh && self.src.awaiting_check(pr, head, &why, &now()?)? {
                        self.pending.borrow_mut().push(*n);
                    }
                    continue;
                }
            }
            let held = refs.get(&rejected(*n));
            if held.map(String::as_str) == Some(head) {
                println!(
                    "#{n} failed checks alone at {}; waiting for a new push",
                    &head[..head.len().min(12)]
                );
                continue;
            }
            if let Some(old) = held {
                self.retain_rejection(&refs, &mut edits, old)?;
                edits.push((rejected(*n), old.clone(), String::new()));
                returned.push((*n, head.to_owned()));
            }
            admitted += 1;
            let r = pin(*n);
            if refs.get(&r).map(String::as_str) != Some(head) {
                let old = refs.get(&r).cloned().unwrap_or_default();
                edits.push((r, old, head.to_owned()));
            }
        }
        if admitted == 0 {
            return Err(hold("None of the requested source revisions are ready"));
        }
        if !edits.is_empty() {
            self.fetch(
                edits
                    .iter()
                    .map(|(_, _, h)| h.as_str())
                    .filter(|h| !h.is_empty()),
            )?;
            self.push(edits)?;
        }
        for (n, head) in returned {
            // A PR lit never sent back has no label to remove; GitHub answers 404 then.
            let _ = self.src.client.delete(&format!(
                "repos/{}/issues/{n}/labels/{}",
                self.src.repository,
                coordinator::RETURNED
            ));
            println!("Took #{n} back at {}.", &head[..head.len().min(12)]);
        }
        Ok(())
    }
    /// A batch about to leave with one PR, while others are still running the required check, waits
    /// for them: at most `--boarding-window` after the lone PR went green, and never when nothing
    /// else is close. True when the batch should wait this pass.
    fn hold_for_boarding(&self, aboard: &str, green: &str, ready: usize) -> Result<bool> {
        let pending = self.pending.borrow();
        if self.boarding == 0 || pending.is_empty() || green.is_empty() {
            return Ok(false);
        }
        let list = pending
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let waited = seconds(green, &now()?)?;
        let branch = self.src.branch;
        if waited >= self.boarding {
            println!("Boarding closed: {aboard} went green {waited}s ago, past the {}s window; leaving with 1 aboard.", self.boarding);
            return Ok(false);
        }
        let left = self.boarding - waited.max(0);
        println!(
            "Batch plan: holding 1 of {ready} ready PRs ({list} still running the required check; up to {left}s more of the {}s window since {aboard} went green).",
            self.boarding
        );
        if self.board {
            println!("Flight board [{branch}] | boarding | 1 aboard ({aboard}) | at check-in: {list} | departs within {left}s");
        }
        Ok(true)
    }
    /// A concurrent or replacement pin may appear after a tick released
    /// unlabelled pins. Do not claim it on the strength of someone else's scan.
    pub(super) fn in_scan(&self, number: u64) -> bool {
        self.scan
            .as_ref()
            .is_none_or(|(_, labelled)| labelled.contains(&number))
    }

    pub(super) fn pins(refs: &Refs) -> Vec<Member> {
        let mut pins = refs
            .iter()
            .filter_map(|(r, h)| {
                let id = r.strip_prefix("refs/heads/lit/ready/")?;
                if id.starts_with('0') || !id.bytes().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                Some((id.parse().ok()?, h.clone()))
            })
            .collect::<Vec<_>>();
        pins.sort();
        pins
    }
    pub(super) fn assemble(
        &self,
        refs: &Refs,
        selected: Option<&[Member]>,
        cut: &Cut,
    ) -> Result<Option<(String, String)>> {
        let limit = cut.limit;
        let base = refs
            .get(&self.target)
            .ok_or("Missing intake target branch")?;
        let pins = Self::pins(refs);
        let requests = selected
            .unwrap_or(&pins)
            .iter()
            .filter(|(n, h)| self.in_scan(*n) && refs.get(&pin(*n)) == Some(h))
            .collect::<Vec<_>>();
        let numbers = requests.iter().map(|(n, _)| *n).collect::<Vec<_>>();
        let found = self.src.settle(self.src.pull_many(&numbers)?)?;
        let mut source = Vec::new();
        let mut green = Vec::new();
        let mut running = false;
        for (n, h) in requests {
            let (pr, pinned) = &found[n];
            let reason = self.src.eligibility(pr, h)?;
            let early = match &reason {
                Some(why) => self.src.boards(pr, h, why)?,
                None => false,
            };
            if reason.is_some() && !early || pinned.as_ref() != Some(h) {
                println!(
                    "Hold #{n}: {}",
                    reason.as_deref().unwrap_or("ready ref changed")
                );
                continue;
            }
            running |= early;
            source.push(object([
                ("number", (*n).into()),
                ("head", h.as_str().into()),
                ("author", pr.field("author")?.field("login")?.clone()),
            ]));
            // Only a fresh cut that may board reads the status time.
            let board = cut.boarding && self.boarding > 0 && !self.pending.borrow().is_empty();
            green.push(if board {
                self.src
                    .trusted(pr, h)
                    .and_then(|s| string(s, "createdAt"))
                    .unwrap_or("")
                    .to_owned()
            } else {
                String::new()
            });
        }
        let ready = source.len();
        let capped = limit.is_some_and(|n| ready > n);
        if let Some(limit) = limit.filter(|&n| ready > n) {
            source.truncate(limit);
            green.truncate(limit);
        }
        if source.is_empty() {
            return Ok(None);
        }
        if running && self.exact && ready == 1 {
            // A batch would run the same tests on the same tree a second time.
            let head = string(&source[0], "head").unwrap();
            self.fetch([base.as_str(), head])?;
            if self.repo.ancestor(base, head)? {
                println!(
                    "Hold #{}: {} is running on the tree that would land",
                    source[0].field("number")?.number()?,
                    self.src.context
                );
                return Ok(None);
            }
        }
        if cut.boarding && source.len() == 1 && limit != Some(1) {
            let first = format!("#{}", source[0].field("number")?.number()?);
            if self.hold_for_boarding(&first, &green[0], ready)? {
                self.boarding_hold.set(true);
                return Ok(None);
            }
        }
        // A limit is named only when it cut the batch; a lane (a suspect group, a singleton) always is.
        let mut reasons = Vec::new();
        if capped || !cut.sized {
            reasons.push(cut.why.as_str());
        }
        if capped {
            reasons.push("the rest wait for the next batch");
        }
        reasons.retain(|r| !r.is_empty());
        let detail = if reasons.is_empty() {
            String::new()
        } else {
            format!(" ({})", reasons.join("; "))
        };
        println!(
            "Batch plan: taking {} of {ready} ready PRs{detail}.",
            source.len()
        );
        Ok(self
            .combine(base, &source, super::repr)?
            .map(|(tip, _)| (base.clone(), tip)))
    }
    /// One batch commit for `source` (each PR's number, head and author) on `base`, without the PRs
    /// that cannot be merged into it, of which `aside` says why; None when none can.
    pub(super) fn combine(
        &self,
        base: &str,
        source: &[Value],
        aside: impl Fn(&Value) -> String,
    ) -> Result<Option<(String, Vec<Member>)>> {
        self.fetch(std::iter::once(base).chain(source.iter().map(|v| string(v, "head").unwrap())))?;
        let mut changes = crate::changes::ordered(&self.repo, base, source)?;
        let state = self.repo.path().join("lit-state");
        let jobs = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8);
        let mut engine = crate::merge::Engine {
            repo: &self.repo,
            state: &state,
            jobs,
            hinted: BTreeSet::new(),
        };
        let stamp = std::env::var("SOURCE_DATE_EPOCH")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| jiff::Timestamp::now().as_second());
        while !changes.is_empty() {
            let batch = crate::run::assemble(
                &mut engine,
                base,
                &changes,
                stamp,
                &BTreeSet::new(),
                &BTreeMap::new(),
            )?;
            for issue in batch.entry.field("pending")?.array()? {
                println!(
                    "Hold #{}: {}",
                    issue.field("number")?.number()?,
                    aside(issue)
                );
            }
            if batch.members.is_empty() {
                return Ok(None);
            }
            match manifest(&self.repo, &batch_name(base, &batch.tip), &batch.tip, base) {
                Ok(aboard) => return Ok(Some((batch.tip, aboard))),
                Err(e @ Error::Resolution(n)) => {
                    println!("Hold #{n}: {e}");
                    changes.retain(|c| c.number != n);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }
    pub(super) fn claim_edits(
        &self,
        refs: &Refs,
        base: &str,
        tip: &str,
        remaining: Vec<Value>,
        previous: Option<&Value>,
        field: Option<(&str, Value)>,
    ) -> Result<Vec<Edit>> {
        let target = refs.get(&self.target).ok_or("Missing target branch")?;
        self.fetch([target.as_str()])?;
        let name = batch_name(base, tip);
        let m = manifest(&self.repo, &name, tip, target)?;
        let (green, _) = self.src.aboard(&m)?;
        let mut row = object([
            ("base", base.into()),
            ("tip", tip.into()),
            ("members", rows(&m)),
            ("remaining", Value::Array(remaining)),
            ("started", Value::String(now()?)),
            ("source_green_at", green),
        ]);
        if let Some((label, _)) = &self.scan {
            row = with(&row, "ready_label", Value::String(label.clone()))?;
        }
        if let Some(red) = previous.and_then(|p| p.get("red")).filter(|r| r.truthy()) {
            row = with(&row, "red", red.clone())?;
        }
        // Spend the previous interruption on this claim only. A different
        // revision, even on the same PR, has never lost a turn.
        if let Some(displaced) = previous.and_then(|p| p.get("displaced")) {
            let owed: BTreeSet<_> = members(displaced)?.into_iter().collect();
            if m.iter().any(|member| owed.contains(member)) {
                row = with(&row, "retry_after_overtake", Value::Bool(true))?;
            }
        }
        if let Some(silent) = previous.and_then(|p| p.get("silent")) {
            row = with(&row, "silent", silent.clone())?;
        }
        if let Some((name, value)) = field {
            row = with(&row, name, value)?;
        }
        let next = self.record(&row, tip)?;
        Ok(vec![
            (
                self.active.clone(),
                refs.get(&self.active).cloned().unwrap_or_default(),
                next,
            ),
            (format!("refs/heads/{name}"), String::new(), tip.into()),
        ])
    }
    pub(super) fn change_record(&self, lock: &str, row: &Value) -> Result<()> {
        self.push(vec![(
            self.active.clone(),
            lock.into(),
            self.record(row, lock)?,
        )])
    }
    pub(super) fn close_later(
        &self,
        lock: &str,
        row: &Value,
        remove: &[Member],
        pending: Vec<Value>,
    ) -> Result<()> {
        self.close_rejecting(lock, row, remove, pending, &[])
    }
    /// Like `close_later`, and also records `reject` (sources proven red at these heads)
    /// so the same push that drops their pins leaves a durable rejection.
    pub(super) fn close_rejecting(
        &self,
        lock: &str,
        row: &Value,
        remove: &[Member],
        pending: Vec<Value>,
        reject: &[Member],
    ) -> Result<()> {
        let mut plan = object([("remove", rows(remove)), ("pending", Value::Array(pending))]);
        if !reject.is_empty() {
            plan = with(&plan, "reject", rows(reject))?;
        }
        self.change_record(lock, &with(row, "closing", plan)?)
    }
    pub(super) fn finish(
        &self,
        refs: &Refs,
        lock: &str,
        record: &Value,
        remove: &[Member],
        pending: Vec<Value>,
    ) -> Result<()> {
        self.finish_rejecting(refs, lock, record, remove, pending, &[])
    }
    pub(super) fn finish_rejecting(
        &self,
        refs: &Refs,
        lock: &str,
        record: &Value,
        remove: &[Member],
        pending: Vec<Value>,
        reject: &[Member],
    ) -> Result<()> {
        self.push(self.finish_edits(refs, lock, record, remove, pending, reject)?)
    }
    /// The ref updates that close `record`: drop the pins of `remove`, record `reject`, and
    /// leave `pending` (or nothing) as the next record.
    pub(super) fn finish_edits(
        &self,
        refs: &Refs,
        lock: &str,
        record: &Value,
        remove: &[Member],
        pending: Vec<Value>,
        reject: &[Member],
    ) -> Result<Vec<Edit>> {
        let mut edits: Vec<_> = remove
            .iter()
            .filter(|(n, h)| refs.get(&pin(*n)) == Some(h))
            .map(|(n, h)| (pin(*n), h.clone(), String::new()))
            .collect();
        for (n, head) in reject {
            let key = rejected(*n);
            let old = refs.get(&key);
            if old == Some(head) {
                continue;
            }
            if let Some(old) = old {
                self.retain_rejection(refs, &mut edits, old)?;
            }
            edits.push((key, old.cloned().unwrap_or_default(), head.clone()));
        }
        // A restart can occur between the atomic fast-forward, closing
        // GitHub's wrapper, and the next claim. Keep only surviving pins.
        let mut displaced = vec![];
        if record
            .get("closing")
            .and_then(|p| p.get("overtaken"))
            .is_some_and(Value::truthy)
        {
            displaced = members(record.field("members")?)?;
            displaced.retain(|(n, h)| refs.get(&pin(*n)) == Some(h));
        }
        // The red counts outlive a batch in the primary lane only: in the parallel one a record
        // without a batch would hold both up.
        let red = record.get("red").filter(|v| v.truthy());
        let primary = self.active.starts_with("refs/heads/lit/active/");
        let silent = record.get("closing").and_then(|p| p.get("silent"));
        let silent = silent.filter(|_| primary);
        let next = if !displaced.is_empty()
            || !pending.is_empty()
            || silent.is_some()
            || (red.is_some()
                && primary
                && (self.limit == Limit::Auto || self.stack == Stack::Auto)
                && !self.originals)
        {
            let mut row = object([("remaining", Value::Array(pending))]);
            if !displaced.is_empty() {
                row = with(&row, "displaced", rows(&displaced))?;
            }
            if let Some(red) = red {
                row = with(&row, "red", red.clone())?;
            }
            if let Some(silent) = silent {
                row = with(&row, "silent", silent.clone())?;
            }
            if record.get("fresh").is_some_and(Value::truthy) {
                row = with(&row, "after_fresh", Value::Bool(true))?;
            }
            self.record(&row, lock)?
        } else {
            String::new()
        };
        edits.push((self.active.clone(), lock.into(), next));
        Ok(edits)
    }
}

/// How one batch is cut from the ready PRs.
pub(super) struct Cut {
    pub limit: Option<usize>,
    /// Why this size, in the plan line.
    pub why: String,
    /// A fresh batch from the ready list: it may wait for PRs about to be ready.
    pub boarding: bool,
    /// `why` names the size limit, which is told only when it cut the batch.
    pub sized: bool,
}
