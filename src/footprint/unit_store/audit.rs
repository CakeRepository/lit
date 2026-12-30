use super::*;
pub(super) struct Audits {
    pub chosen: BTreeSet<String>,
    vouchers: BTreeMap<String, Vec<String>>,
    book: Map,
}
impl Audits {
    pub fn load(config: &Settings) -> Result<Map> {
        let mut book = config
            .audit_book
            .as_ref()
            .map(|p| crate::proof::load_book(p))
            .transpose()?
            .unwrap_or(Value::Object(Map::new()))
            .object()?
            .clone();
        book.entry("signers".into())
            .or_insert_with(|| Value::Object(Map::new()));
        book.entry("parent".into()).or_insert(Value::Null);
        Ok(book)
    }

    pub fn new(
        book: Map,
        config: &Settings,
        units: &[String],
        decisions: &BTreeMap<String, plan::Decision>,
        commit: &str,
    ) -> Result<Self> {
        let mut rng = crate::sampling::Sampler::from_commit(commit);
        let mut chosen = BTreeSet::new();
        let mut vouchers = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for name in units {
            if !seen.insert(name) {
                continue;
            }
            // Remote units still occupy their original audit positions.
            let Some(decision) = decisions.get(name) else {
                rng.sample();
                continue;
            };
            if !decision.reuse() {
                // A peer recording a new hit cannot shift later audit draws.
                if config.shards > 1 || config.partition.is_some() {
                    rng.sample();
                }
                continue;
            }
            let mut rate = config.audit_rate;
            if config.audit_book.is_some() && !decision.signers.is_empty() {
                for signer in &decision.signers {
                    let clean = book["signers"]
                        .get(signer)
                        .and_then(|s| s.get("clean"))
                        .map(Value::number)
                        .transpose()?
                        .unwrap_or(0);
                    rate = rate.max(0.5f64.powi((clean / 20).min(64) as i32).max(0.05));
                }
                vouchers.insert(name.clone(), decision.signers.clone());
            }
            if rng.sample() < rate {
                chosen.insert(name.clone());
            }
        }
        if config.mode == "plan" {
            chosen.clear();
        }
        Ok(Self {
            chosen,
            vouchers,
            book,
        })
    }

    pub fn disprove(&self, config: &Settings, name: &str) -> Result<()> {
        if config.mode != "enforce" || !self.chosen.contains(name) {
            return Ok(());
        }
        if let (Some(path), Some(signers)) = (&config.audit_book, self.vouchers.get(name)) {
            let mut failures = BTreeMap::new();
            for signer in signers {
                failures.entry(signer.clone()).or_insert((0, 0)).1 += 1;
            }
            commit_audits(path, &self.book, &failures)?;
        }
        Ok(())
    }

    pub fn finish(
        &self,
        config: &Settings,
        here: &BTreeSet<String>,
        ran: &Map,
        batch_ok: bool,
    ) -> Result<Value> {
        let mut counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        let Some(path) = config
            .audit_book
            .as_ref()
            .filter(|_| config.mode == "enforce")
        else {
            return Ok(Value::Object(Map::new()));
        };
        for name in self.chosen.intersection(here) {
            let ok = if let Some(u) = ran.get(name) {
                u.field("exit_code")? == &0u64.into()
            } else {
                batch_ok
            };
            for signer in self.vouchers.get(name).into_iter().flatten() {
                let count = counts.entry(signer.clone()).or_default();
                if ok {
                    count.0 += 1;
                } else {
                    count.1 += 1;
                }
            }
        }
        // Failed signers were reset during tracing. Include them in the
        // receipt, but neither charge twice nor credit their other passes.
        let clean: BTreeMap<_, _> = counts
            .iter()
            .filter(|(_, (_, wrong))| *wrong == 0)
            .map(|(s, c)| (s.clone(), *c))
            .collect();
        if !clean.is_empty() {
            commit_audits(path, &self.book, &clean)?;
        }
        Ok(Value::Object(
            counts
                .into_iter()
                .map(|(s, (ok, wrong))| (s, object([("ok", ok.into()), ("wrong", wrong.into())])))
                .collect(),
        ))
    }
}

fn commit_audits(path: &Path, planned: &Map, counts: &BTreeMap<String, (u64, u64)>) -> Result<()> {
    // Lock a stable sibling, since saving replaces the book's inode.
    // Never hold the lock while running a test.
    let mut sibling = path.as_os_str().to_owned();
    sibling.push(".lock");
    let sibling = Path::new(&sibling);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| files::error(dir, e))?;
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sibling)
        .map_err(|e| files::error(sibling, e))?;
    lock.lock().map_err(|e| files::error(sibling, e))?;
    let Value::Object(mut latest) = crate::proof::load_book(path)? else {
        return Err("Invalid audit book".into());
    };
    let before = planned["signers"].object()?;
    let same_parent = latest.get("parent").unwrap_or(&Value::Null) == &planned["parent"];
    let Value::Object(signers) = latest
        .entry("signers".into())
        .or_insert_with(|| Value::Object(Map::new()))
    else {
        return Err("Invalid audit book signers".into());
    };
    if !same_parent || !before.keys().all(|s| signers.contains_key(s)) {
        return Err("Audit book replaced during validation".into());
    }
    // Filename order is not a history of independent audits. A miss
    // resets this signer for the entire invocation, including later names.
    let now = jiff::Timestamp::now();
    for (signer, &(ok, wrong)) in counts {
        let prior = before.get(signer);
        let row = signers.entry(signer.clone()).or_insert_with(|| {
            object([
                ("clean", 0u64.into()),
                ("failed", 0u64.into()),
                ("reset", Value::Null),
            ])
        });
        let Value::Object(state) = row else {
            return Err("Invalid signer audit record".into());
        };
        // Only passes planned since the last reset may earn trust.
        if wrong == 0 {
            let zero = Value::from(0u64);
            if prior.and_then(|r| r.get("failed")).unwrap_or(&zero)
                != state.get("failed").unwrap_or(&zero)
                || prior.and_then(|r| r.get("reset")).unwrap_or(&Value::Null)
                    != state.get("reset").unwrap_or(&Value::Null)
            {
                continue;
            }
        }
        let (key, increment) = if wrong == 0 {
            ("clean", ok)
        } else {
            ("failed", wrong)
        };
        let total = state
            .get(key)
            .map(Value::number)
            .transpose()?
            .unwrap_or(0)
            .checked_add(increment)
            .ok_or("Signer audit count overflow")?;
        state.insert(key.into(), total.into());
        if wrong != 0 {
            state.insert("clean".into(), 0u64.into());
            let cutoff = match state.get("reset") {
                None | Some(Value::Null) => now,
                Some(t) => now.max(t.string()?.parse().map_err(|_| "Invalid audit reset")?),
            };
            state.insert("reset".into(), Value::String(cache::iso(cutoff)));
        }
    }
    latest.insert("version".into(), 1u64.into());
    save(path, &Value::Object(latest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_merge_counts_without_erasing_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/book.json");
        let planned = crate::proof::load_book(&path).unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (path, planned, start) = (&path, &planned, &start);
                scope.spawn(move || {
                    let counts = BTreeMap::from([
                        ("clean".into(), (1, 0)),
                        ("mixed".into(), (1 - i % 2, i % 2)),
                    ]);
                    start.wait();
                    commit_audits(path, planned.object().unwrap(), &counts).unwrap();
                });
            }
        });
        let latest = crate::proof::load_book(&path).unwrap();
        let rows = latest.field("signers").unwrap();
        let mixed = rows.field("mixed").unwrap();
        assert_eq!(
            rows.field("clean").unwrap().field("clean").unwrap(),
            &8u64.into()
        );
        assert_eq!(mixed.field("failed").unwrap(), &4u64.into());
        assert_eq!(mixed.field("clean").unwrap(), &0u64.into());
        assert!(mixed.field("reset").unwrap().truthy());
    }
}
