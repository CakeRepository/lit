//! A file-level vote is also a constraint on later function-level reuse.
use super::*;

/// All units in a job share the same on-disk table for an object ID.
/// Remember disagreements even if a different unit will publish the table.
#[derive(Default)]
pub(super) struct Tables {
    // None is a permanent disagreement for the duration of this import.
    fingerprints: BTreeMap<String, Option<String>>,
}

impl Tables {
    pub fn observe(&mut self, tables: Option<&Value>) {
        if let Some(Value::Object(tables)) = tables {
            for (oid, table) in tables {
                let hash = crate::sha256::hex(paths::sorted(table, false).as_bytes());
                self.fingerprints
                    .entry(oid.clone())
                    .and_modify(|seen| {
                        if seen.as_ref() != Some(&hash) {
                            *seen = None;
                        }
                    })
                    .or_insert(Some(hash));
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Coverage {
    paths: BTreeMap<String, (String, BTreeSet<String>)>,
    version: Option<Value>,
}

impl Coverage {
    pub fn read(bundle: &Value, name: &str, tables: Option<&Value>) -> Self {
        let mut paths = BTreeMap::new();
        let Some(Value::Object(reads)) = bundle
            .get("units")
            .and_then(|u| u.get(name))
            .and_then(|u| u.get("symbols"))
        else {
            return Self::default();
        };
        for (path, ran) in reads {
            if let Some(evidence) = evidence(bundle, path, ran, tables) {
                paths.insert(path.clone(), evidence);
            }
        }
        Self {
            paths,
            version: bundle
                .get("units")
                .and_then(|u| u.get(name))
                .and_then(|unit| unit.get("symbol_coverage"))
                .cloned(),
        }
    }

    /// Intersect the paths with evidence and union the functions they require.
    /// A missing observation leaves the normal whole-file check in force.
    pub fn combine(&mut self, mut other: Self) {
        // An older observation can miss a function that returned on its
        // opening line. A newer witness cannot repair that earlier run.
        if self.version != other.version {
            self.paths.clear();
            return;
        }
        self.paths.retain(|path, (oid, names)| {
            let Some((next, ran)) = other.paths.remove(path) else {
                return false;
            };
            if *oid != next {
                return false;
            }
            names.extend(ran);
            true
        });
    }

    pub fn apply(self, bundle: &mut Value, name: &str, tables: &Tables) {
        let Value::Object(b) = bundle else { return };
        let Some(Value::Object(units)) = b.get_mut("units") else {
            return;
        };
        let Some(Value::Object(unit)) = units.get_mut(name) else {
            return;
        };
        let mut combined = Map::new();
        for (path, (oid, names)) in self.paths {
            if tables.fingerprints.get(&oid).is_some_and(Option::is_some) {
                let mut names: Vec<_> = names.into_iter().collect();
                names.sort_by(|a, b| paths::compare(a, b));
                combined.insert(
                    path,
                    Value::Array(names.into_iter().map(Value::String).collect()),
                );
            }
        }
        if combined.is_empty() {
            unit.remove("symbols");
        } else {
            unit.insert("symbols".into(), Value::Object(combined));
        }
    }
}

fn evidence(
    bundle: &Value,
    path: &str,
    ran: &Value,
    tables: Option<&Value>,
) -> Option<(String, BTreeSet<String>)> {
    let oid = bundle
        .get("tracked")?
        .get(path)?
        .array()
        .ok()?
        .get(1)?
        .string()
        .ok()?;
    let table = tables?.get(oid)?;
    let mut names = BTreeSet::new();
    for entry in ran.array().ok()? {
        let name = entry.string().ok()?;
        table.get(name)?.string().ok()?;
        names.insert(name.to_owned());
    }
    (!names.is_empty()).then(|| (oid.to_owned(), names))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mixed_quorum_cannot_upgrade_an_older_observation() {
        let old = paths::parse(
            br#"{"tracked":{"a":["100644","1"]},"units":{"t":{"symbols":{"a":["x"]}}}}"#,
        )
        .unwrap();
        let new = paths::parse(br#"{"tracked":{"a":["100644","1"]},"units":{"t":{"symbol_coverage":"inclusive-v1","symbols":{"a":["x"]}}}}"#).unwrap();
        let tables = paths::parse(br#"{"1":{"x":"x"}}"#).unwrap();
        for (first, second) in [(&new, &old), (&old, &new)] {
            let mut coverage = Coverage::read(first, "t", Some(&tables));
            assert!(coverage.paths.contains_key("a"));
            coverage.combine(Coverage::read(second, "t", Some(&tables)));
            assert!(coverage.paths.is_empty());
        }
    }

    #[test]
    fn all_observations_constrain_reuse_even_if_a_table_conflict_arrives_later() {
        let record = |reads: &[u8]| {
            let tracked = paths::parse(br#"{"a":["100644","1"],"b":["100644","2"]}"#).unwrap();
            let units = object([("test", object([("symbols", paths::parse(reads).unwrap())]))]);
            object([("tracked", tracked), ("units", units)])
        };
        let first = record(br#"{"a":["z"],"b":["x"]}"#);
        let second = record(br#"{"a":["a","a"]}"#);
        let tables = paths::parse(br#"{"1":{"a":"a","z":"z"},"2":{"x":"x"}}"#).unwrap();
        let different = paths::parse(br#"{"1":{"a":"new","z":"z"}}"#).unwrap();
        let mut seen = Tables::default();
        seen.observe(Some(&tables));
        for (a, b) in [(&first, &second), (&second, &first)] {
            let mut bundle = a.clone();
            let mut coverage = Coverage::read(a, "test", Some(&tables));
            coverage.combine(Coverage::read(b, "test", Some(&tables)));
            coverage.apply(&mut bundle, "test", &seen);
            assert_eq!(
                bundle.get("units"),
                Some(&paths::parse(br#"{"test":{"symbols":{"a":["a","z"]}}}"#).unwrap())
            );
        }
        seen.observe(Some(&different));
        seen.observe(Some(&tables));
        let mut bundle = first.clone();
        Coverage::read(&first, "test", Some(&tables)).apply(&mut bundle, "test", &seen);
        assert_eq!(
            bundle.get("units"),
            Some(&paths::parse(br#"{"test":{"symbols":{"b":["x"]}}}"#).unwrap())
        );
        Coverage::read(&first, "test", None).apply(&mut bundle, "test", &seen);
        assert_eq!(
            bundle.get("units"),
            Some(&paths::parse(br#"{"test":{}}"#).unwrap())
        );
    }
}
