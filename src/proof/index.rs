//! The last completed take defines which records can be used. Old files
//! can remain on disk without being evidence for the current import.
use super::*;

// '@' cannot begin a job name.
const SNAPSHOT: &str = "@lit-proof-store.json";
const KIND: &str = "lit-proof-store-v1";
const SIGNERS: &str = "proof-signers.json";

fn optional(path: &Path) -> Result<Option<Value>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => paths::read(path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(format!("Invalid proof index: {}", path.display())),
    }
}

fn digest(index: &Value) -> String {
    crate::sha256::hex(paths::sorted(index, false).as_bytes())
}

fn jobs(snapshot: &Value) -> Result<&Map> {
    if field(snapshot, "kind") != Some(KIND) {
        return Err("Unknown proof store format".into());
    }
    map(snapshot.field("jobs")?)
}

fn publish(store: &Path, current: Map) -> Result<()> {
    save(
        &store.join(SNAPSHOT),
        &object([("kind", KIND.into()), ("jobs", Value::Object(current))]),
    )
}

/// Withdraw the previous set before writing records. An interrupted write
/// leaves no partial set available. A fresh empty take still creates nothing.
pub(super) fn begin(store: &Path, has_jobs: bool) -> Result<()> {
    if let Some(previous) = optional(&store.join(SNAPSHOT))? {
        jobs(&previous)?;
    }
    if has_jobs || store.exists() {
        publish(store, Map::new())?;
    }
    Ok(())
}

pub(super) fn write_job(dir: &Path, signers: Map) -> Result<Value> {
    let index = Value::Object(signers);
    save(&dir.join(SIGNERS), &index)?;
    Ok(Value::String(digest(&index)))
}

pub(super) fn finish(store: &Path, current: Map) -> Result<()> {
    if !current.is_empty() {
        publish(store, current)?;
    }
    Ok(())
}

/// None denotes a plain unit store. An empty map authorizes no records.
pub(crate) struct Index(Option<BTreeMap<String, Vec<String>>>);

impl Index {
    pub fn read(dir: &Path) -> Self {
        Self::load(dir).unwrap_or_else(|_| Self(Some(BTreeMap::new())))
    }

    fn load(dir: &Path) -> Result<Self> {
        let store = dir.parent().ok_or("Missing store")?;
        let snapshot = optional(&store.join(SNAPSHOT))?;
        let expected = if let Some(ref snapshot) = snapshot {
            let job = dir
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Missing job")?;
            Some(jobs(snapshot)?.get(job).ok_or("Inactive job")?.string()?)
        } else {
            None
        };
        let index = optional(&dir.join(SIGNERS))?;
        if let Some(expected) = expected {
            if digest(index.as_ref().ok_or("Missing signer index")?) != expected {
                return Err("Mismatched signer index".into());
            }
        }
        let Some(index) = index else {
            return Ok(Self(None));
        };
        let mut active = BTreeMap::new();
        for (name, row) in map(&index)? {
            let mut names = Vec::new();
            for signer in row.array()? {
                let signer = signer.string()?;
                if signer.is_empty() {
                    return Err("Empty proof signer".into());
                }
                names.push(signer.to_owned());
            }
            if !names.is_empty() {
                active.insert(name.clone(), names);
            }
        }
        Ok(Self(Some(active)))
    }

    pub fn allows(&self, name: &str) -> bool {
        self.0.as_ref().is_none_or(|index| index.contains_key(name))
    }

    pub fn local(&self) -> bool {
        self.0.is_none()
    }

    pub fn signers(&self, name: &str) -> Vec<String> {
        self.0
            .as_ref()
            .and_then(|i| i.get(name))
            .cloned()
            .unwrap_or_default()
    }

    // Do not open a retired file, even to discover its name.
    pub fn paths(&self, directory: &Path) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        if let Some(active) = &self.0 {
            for name in active.keys() {
                paths.push(crate::store::unit_path(directory, name)?);
            }
        } else {
            let dir = directory.join("units");
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
                Err(e) => return Err(files::error(&dir, e)),
            };
            for entry in entries {
                let path = entry.map_err(|e| e.to_string())?.path();
                if path.extension().is_some_and(|e| e == "json") {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        Ok(paths)
    }

    // A historical bundle can also mention a sibling with a current name.
    // Only the record at that name's own path was selected by take.
    pub fn includes(&self, dir: &Path, path: &Path, name: &str) -> bool {
        let Ok(generation) = crate::store::unit_generation(dir, name) else {
            return false;
        };
        if generation > 0 {
            return self.local()
                && crate::store::unit_record(dir, name, generation).is_ok_and(|p| p == path);
        }
        if let Some((prefix, _)) = path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.split_once(".recheck-"))
        {
            if crate::store::unit_path(dir, name)
                .is_ok_and(|p| p.file_stem() == Some(prefix.as_ref()))
            {
                return false;
            }
        }
        self.0.is_none()
            || (self.allows(name) && crate::store::unit_path(dir, name).is_ok_and(|p| p == path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_paths_require_the_current_local_counter() {
        use crate::store::{invalidate, unit_counter, unit_path, unit_record};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("job");
        let view = Index::read(&dir);
        let counter = unit_counter(&dir, "a").unwrap();
        let original = unit_path(&dir, "a").unwrap();
        let recovery = unit_record(&dir, "a", 1).unwrap();
        assert!(view.includes(&dir, &original, "a"));
        assert!(!view.includes(&dir, &recovery, "a"));
        invalidate(&counter).unwrap();
        assert!(!view.includes(&dir, &original, "a"));
        assert!(view.includes(&dir, &recovery, "a"));
        invalidate(&counter).unwrap();
        assert!(!view.includes(&dir, &recovery, "a"));
        std::fs::write(&counter, b"").unwrap();
        assert!(!view.includes(&dir, &original, "a"));
        assert!(!view.includes(&dir, &recovery, "a"));
        assert!(view.includes(&dir, &unit_path(&dir, "b").unwrap(), "b"));
    }

    #[test]
    fn only_the_published_jobs_and_their_own_unit_records_are_current() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path();
        let a = store.join("a");
        let b = store.join("b");
        let file = crate::store::unit_path(&a, "current").unwrap();
        let rows = Map::from([("current".into(), Value::Array(vec!["one".into()]))]);
        assert!(Index::read(&a).allows("plain"));
        write_job(&b, rows.clone()).unwrap();
        assert!(Index::read(&b).allows("current"));
        assert!(!Index::read(&b).allows("unlisted"));

        begin(store, true).unwrap();
        let hash = write_job(&a, rows).unwrap();
        assert!(!Index::read(&a).allows("current"));
        assert!(!Index::read(&b).allows("current"));
        finish(store, Map::from([("a".into(), hash)])).unwrap();
        let view = Index::read(&a);
        assert_eq!(view.paths(&a).unwrap(), std::slice::from_ref(&file));
        assert!(Index::read(&b).paths(&b).unwrap().is_empty());
        assert!(view.includes(&a, &file, "current"));
        assert!(!view.includes(&a, &file, "unlisted"));
        assert!(!view.includes(&a, &a.join("units/old.json"), "current"));
        assert!(!Index::read(&b).allows("current"));

        write_job(
            &a,
            Map::from([("current".into(), Value::Array(vec!["different".into()]))]),
        )
        .unwrap();
        assert!(!Index::read(&a).allows("current"));
        assert_eq!(view.signers("current"), ["one"]);
        begin(store, false).unwrap();
        assert!(!Index::read(&a).allows("current"));
    }
}
