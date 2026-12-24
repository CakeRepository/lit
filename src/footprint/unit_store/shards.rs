//! Worker ownership must survive changes to the cache while workers start.
//! A plan contains only worker numbers. It can never make a unit reusable.
use super::*;
use std::io::{ErrorKind, Write};

fn digest(value: Value) -> String {
    crate::sha256::hex(paths::sorted(&value, false).as_bytes())
}

pub(super) struct Partition {
    pub index: usize,
    pub count: usize,
    pub file: PathBuf,
}

impl Partition {
    pub fn select(&self, population: &[String]) -> Result<(Vec<String>, String)> {
        let plan = paths::read(&self.file)?;
        let groups = plan.array()?;
        if groups.len() != self.count {
            return Err("Expected one unit list per partition".into());
        }
        let mut names = Vec::new();
        for group in groups {
            names.extend(strings(group)?.into_iter().map(str::to_owned));
        }
        if sort_names(names) != population {
            return Err("Partitions must cover every unit exactly once".into());
        }
        let mine = strings(&groups[self.index - 1])?
            .into_iter()
            .map(str::to_owned)
            .collect();
        Ok((sort_names(mine), digest(plan)))
    }
}

pub(super) fn validate_run(id: &str, mode: &str) -> Result<()> {
    if id.len() > 128
        || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
    {
        return Err("Invalid shard run ID".into());
    }
    if !matches!(mode, "enforce" | "shadow") {
        return Err("Only shadow and enforce can produce shard run receipts".into());
    }
    Ok(())
}

pub(super) fn key(
    job: &str,
    commit: &str,
    mode: &str,
    shards: usize,
    units: &[String],
    pinned: &BTreeSet<String>,
) -> String {
    let members = units.iter().map(|name| {
        Value::Array(vec![
            Value::String(name.clone()),
            Value::Bool(pinned.contains(name)),
        ])
    });
    digest(Value::Array(vec![
        "lit-shards-v1".into(),
        job.into(),
        commit.into(),
        mode.into(),
        (shards as u64).into(),
        Value::Array(members.collect()),
    ]))
}

fn assign(
    units: &[String],
    decisions: &BTreeMap<String, plan::Decision>,
    required: &BTreeSet<String>,
    config: &Settings,
) -> Result<Value> {
    let mut owners = vec![0u64.into(); units.len()];
    // Keep today's weighted split. Assign the remaining names independently
    // so a later worker can still run them if their evidence changes.
    for needed in [true, false] {
        let mut loads = vec![0.0f64; config.shards];
        let mut pool = Vec::new();
        for (pos, name) in units.iter().enumerate() {
            if required.contains(name) != needed {
                continue;
            }
            let w = number(&decisions[name].seconds())?;
            let weight = if w == 0.0 { 0.1 } else { w };
            if config.pinned.contains(name) {
                loads[0] += weight;
            } else {
                pool.push((pos, weight));
            }
        }
        // Positions are already in canonical name order.
        pool.sort_by(|(a, wa), (b, wb)| wb.total_cmp(wa).then_with(|| a.cmp(b)));
        for (pos, weight) in pool {
            let i = (0..loads.len())
                .min_by(|&a, &b| loads[a].total_cmp(&loads[b]))
                .unwrap();
            loads[i] += weight;
            owners[pos] = (i as u64).into();
        }
    }
    Ok(Value::Array(owners))
}

pub(super) fn fingerprint(key: &str, owners: &Value) -> String {
    digest(Value::Array(vec![key.into(), owners.clone()]))
}

// Publish exactly once, before any unit can write a new record. Even a
// concurrent worker with a different local proposal reads the winning plan.
fn publish(path: &Path, key: &str, owners: Value) -> std::io::Result<()> {
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    let hash = fingerprint(key, &owners);
    let data = object([("owners", owners), ("digest", Value::String(hash))]);
    writeln!(tmp, "{}", paths::sorted(&data, false))?;
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error),
    }
}

pub(super) fn claim(
    dir: &Path,
    commit: &str,
    units: &[String],
    decisions: &BTreeMap<String, plan::Decision>,
    required: Vec<String>,
    config: &Settings,
) -> Result<(Vec<String>, String, Vec<String>)> {
    let id = key(
        &config.job,
        commit,
        &config.mode,
        config.shards,
        units,
        &config.pinned,
    );
    if config.shards == 1 {
        let hash = fingerprint(&id, &Value::Array(vec![0u64.into(); units.len()]));
        let ran = required.iter().collect::<BTreeSet<_>>();
        let skipped = units.iter().filter(|n| !ran.contains(n)).cloned().collect();
        return Ok((required, hash, skipped));
    }
    let path = dir.join("shards").join(format!("{id}.json"));
    let required = required.into_iter().collect::<BTreeSet<_>>();
    if !path.try_exists().map_err(|e| files::error(&path, e))? {
        let owners = assign(units, decisions, &required, config)?;
        publish(&path, &id, owners).map_err(|e| files::error(&path, e))?;
    }
    let invalid = || format!("Invalid shard plan: {}", path.display());
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return Err(invalid());
    }
    let data = paths::read(&path)?;
    let owners = data.field("owners")?;
    let order = owners.array()?;
    let hash = fingerprint(&id, owners);
    if order.len() != units.len() || data.field("digest")?.string()? != hash {
        return Err(invalid());
    }
    let mut mine = Vec::new();
    let mut skipped = Vec::new();
    for (name, owner) in units.iter().zip(order) {
        let i = owner.number()?;
        if i >= config.shards as u64 || (i != 0 && config.pinned.contains(name)) {
            return Err(invalid());
        }
        if i == config.shard as u64 {
            if required.contains(name) {
                mine.push(name.clone());
            } else {
                skipped.push(name.clone());
            }
        }
    }
    Ok((mine, hash, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_proposals_cannot_replace_a_published_shard_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shards/key.json");
        let owners = Value::Array(vec![0u64.into(), 1u64.into()]);
        publish(&path, "key", owners.clone()).unwrap();
        publish(&path, "key", Value::Array(vec![1u64.into(), 0u64.into()])).unwrap();
        let data = paths::read(&path).unwrap();
        assert_eq!(data.field("owners").unwrap(), &owners);
        let hash = data.field("digest").unwrap().string().unwrap();
        assert_eq!(hash, fingerprint("key", &owners));
        assert_ne!(hash, fingerprint("different", &owners));
    }
}
