use super::*;
pub(super) fn symbol_path(dir: &Path, oid: &str) -> Result<PathBuf> {
    if !crate::snapshot::valid_oid(oid) {
        return Err("Invalid symbol blob identity".into());
    }
    Ok(dir.join("symbols").join(format!("{oid}.json")))
}
pub(super) fn slice(bundle: &Value, name: &str) -> Result<Value> {
    let mut out = bundle
        .object()?
        .iter()
        .filter(|(k, _)| {
            !matches!(
                k.as_str(),
                "units" | "tracked" | "external" | "listing_children" | "each"
            )
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect::<Map>();
    let unit = bundle.field("units")?.field(name)?;
    out.insert(
        "units".into(),
        Value::Object(BTreeMap::from([(name.into(), unit.clone())])),
    );
    for k in ["tracked", "external"] {
        let all = bundle.field(k)?;
        let subset = strings(unit.field(k)?)?
            .into_iter()
            .map(|p| Ok((p.into(), all.field(p)?.clone())))
            .collect::<Result<Map>>()?;
        out.insert(k.into(), Value::Object(subset));
    }
    let children = unit
        .field("listings")?
        .object()?
        .keys()
        .filter_map(|p| {
            bundle
                .get("listing_children")?
                .get(p)
                .map(|v| (p.clone(), v.clone()))
        })
        .collect();
    out.insert("listing_children".into(), Value::Object(children));
    out.insert(
        "each".into(),
        if let Some(each) = bundle.get("each").filter(|v| v.truthy()) {
            Value::Object(BTreeMap::from([(name.into(), each.field(name)?.clone())]))
        } else {
            Value::Null
        },
    );
    Ok(Value::Object(out))
}
#[derive(Clone)]
pub(super) struct Decision {
    pub reasons: Vec<Value>,
    pub prior: Option<(Value, Value)>,
    pub functions: Vec<String>,
    pub proof: Option<PathBuf>,
    pub signers: Vec<String>,
    /// Why the changes under --affected-by could reach the unit. Empty without that option.
    pub affected: Vec<Value>,
}
impl Decision {
    pub(super) fn miss(reason: &str) -> Self {
        let reasons = vec![object([("kind", reason.into())])];
        Self {
            // Without a usable record nothing says what the unit reads.
            affected: reasons.clone(),
            reasons,
            prior: None,
            functions: vec![],
            proof: None,
            signers: Vec::new(),
        }
    }
    pub fn reuse(&self) -> bool {
        self.reasons.is_empty()
    }
    pub fn seconds(&self) -> Value {
        self.prior
            .as_ref()
            .map(|(_, s)| s.clone())
            .unwrap_or(0u64.into())
    }
    pub fn json(&self) -> Value {
        let mut v = Map::from([
            ("reuse".into(), Value::Bool(self.reuse())),
            ("reasons".into(), Value::Array(self.reasons.clone())),
        ]);
        if let Some((c, s)) = &self.prior {
            v.insert("prior_commit".into(), c.clone());
            v.insert("prior_seconds".into(), s.clone());
        }
        if !self.functions.is_empty() {
            v.insert("unchanged_functions".into(), names(&self.functions));
        }
        if let Some(p) = &self.proof {
            v.insert(
                "proof".into(),
                Value::String(paths::path_key(p.as_os_str().as_encoded_bytes())),
            );
        }
        Value::Object(v)
    }
}
/// Function coverage can explain content changes only within the same regular file mode.
fn same_source_mode(entry: Option<&workspace::Entry>, mode: &str) -> bool {
    matches!(mode, "100644" | "100755") && entry.is_some_and(|e| e.kind == "blob" && e.mode == mode)
}

/// Changed paths with their old blob when code comparison is possible.
pub(super) struct Since<'a> {
    repo: &'a Repo,
    base: Workspace,
    before: BTreeMap<String, Option<String>>,
    /// Digests of the blobs before, read when a unit ran functions in the file.
    versions: BTreeMap<String, Option<Value>>,
}
impl<'a> Since<'a> {
    pub(super) fn commit(&self) -> &str {
        &self.base.commit
    }
    pub(super) fn new(repo: &'a Repo, revision: &str) -> Result<Self> {
        let old = Workspace::new(repo, revision, None)?;
        let new = Workspace::new(repo, "HEAD", None)?;
        let mut before = BTreeMap::new();
        for path in old.entries.keys().chain(new.entries.keys()) {
            let (was, now) = (old.entries.get(path), new.entries.get(path));
            if let (Some(a), Some(b)) = (was, now) {
                let same = a.mode == b.mode && a.kind == b.kind && a.oid == b.oid;
                if same || (a.kind == "tree" && b.kind == "tree") {
                    continue;
                }
            }
            if !path.is_empty() && was.map(|e| e.listing_kind()) != now.map(|e| e.listing_kind()) {
                // A path that came, went or changed kind also changes its parent listing.
                let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
                before.entry(parent.to_owned()).or_insert(None);
            }
            let blob = was
                .filter(|e| same_source_mode(now, &e.mode))
                .map(|e| e.oid.string());
            before.insert(path.clone(), blob.transpose()?.map(str::to_owned));
        }
        Ok(Self {
            repo,
            base: old,
            before,
            versions: BTreeMap::new(),
        })
    }
    /// The file as it was, which no unit need have recorded.
    fn version(&mut self, path: &str) -> Option<&Value> {
        let oid = self.before.get(path)?.as_deref()?;
        let repo = self.repo;
        self.versions
            .entry(path.to_owned())
            .or_insert_with(|| {
                let blob = repo.bytes(&["cat-file", "blob", oid], None).ok()?;
                symbols::version(path, &blob)
            })
            .as_ref()
    }
}
/// Whether the code a unit ran in this file is the same in a stored version and in the checkout.
fn same_code(
    dir: &Path,
    versions: &mut BTreeMap<String, Option<Value>>,
    tables: &mut symbols::Tables,
    ctx: &symbols::Context,
    oid: &str,
    ran: &Value,
) -> Result<bool> {
    let file = symbol_path(dir, oid)?;
    let version = versions
        .entry(oid.to_owned())
        .or_insert_with(|| paths::read(&file).ok());
    match version {
        Some(old) => tables.unaffected(ctx, old, ran),
        None => Ok(false),
    }
}
pub(super) fn from_store(
    dir: &Path,
    current: crate::proof::index::Index,
    names: &[String],
    work: &mut Workspace,
    settings: &Settings,
    epochs: Option<&BTreeMap<String, u64>>,
    mut since: Option<&mut Since>,
) -> Result<BTreeMap<String, Decision>> {
    let mut decisions = BTreeMap::new();
    let mut tables = symbols::Tables::default();
    let mut versions = BTreeMap::new();
    let ignore = settings
        .ignore
        .iter()
        .map(|p| Pattern::new(p))
        .collect::<Vec<_>>();
    let opt = compare::Options {
        env: false,
        host: settings.host,
        allow_network: settings.network,
        names: settings.names_mode,
    };
    for name in names {
        let epoch = match epochs {
            Some(starts) => starts[name],
            None => crate::store::unit_generation(dir, name)?,
        };
        let reason = if epoch == 0 { "new" } else { "disproved" };
        if !current.allows(name) || (epoch > 0 && !current.local()) {
            decisions.insert(name.clone(), Decision::miss(reason));
            continue;
        }
        let Some(bundle) = paths::read(&crate::store::unit_record(dir, name, epoch)?)
            .ok()
            .filter(|b| {
                b.get("kind") == Some(&"lit-unit-footprints".into())
                    && b.get("units").and_then(|u| u.get(name)).is_some()
            })
        else {
            decisions.insert(name.clone(), Decision::miss(reason));
            continue;
        };
        // Missing observations cannot rule out an affected path either.
        if !compare::checkout_evidence(&bundle) {
            decisions.insert(name.clone(), Decision::miss("unchecked_index"));
            continue;
        }
        let args = invocation::expand(&settings.template, name, !settings.symbols.is_empty());
        if invocation::recorded(&bundle, name) != Some(invocation::identity(&settings.cwd, args)) {
            decisions.insert(name.clone(), Decision::miss("invocation"));
            continue;
        }
        if !compare::covers_ignored_environment(&bundle, &settings.ignore) {
            decisions.insert(name.clone(), Decision::miss("environment_policy"));
            continue;
        }
        let unit = bundle.field("units")?.field(name)?;
        let view = unit_manifest(&bundle, unit)?;
        let mut reasons = compare::compare_unit(&view, &bundle, work, &opt)?;
        let mut since_only = Vec::new();
        if let Some(since) = since.as_deref_mut() {
            // A record newer than the commit can already hold what the change says. Then only the commit differs from it.
            let opt = compare::Options { host: false, ..opt };
            for r in compare::compare_unit(&view, &bundle, &mut since.base, &opt)? {
                let path = r.get("path").map(Value::string).transpose()?;
                if path.is_some_and(|p| since.before.contains_key(p)) && !reasons.contains(&r) {
                    since_only.push(r);
                }
            }
        }
        reasons.extend(compare::filtered_environment_changes(&bundle, &ignore)?);
        let mut old_scratch = bundle
            .get("scratch")
            .map(strings)
            .transpose()?
            .unwrap_or_default();
        old_scratch.sort_unstable_by(|a, b| paths::compare(a, b));
        let sorted_scratch = super::super::sorted(&settings.scratch);
        if old_scratch != sorted_scratch {
            reasons.push(object([
                ("kind", "scratch".into()),
                (
                    "before",
                    bundle
                        .get("scratch")
                        .cloned()
                        .unwrap_or(Value::Array(vec![])),
                ),
                ("now", super::super::names(sorted_scratch)),
            ]));
        }
        let mut kept = Vec::new();
        let mut functions = Vec::new();
        let mut loaded = bundle
            .field("tracked")?
            .object()?
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        if let Some(Value::Object(untracked)) = bundle.get("untracked") {
            loaded.extend(untracked.keys().cloned());
        }
        let covered = unit.get("symbol_coverage") == Some(&symbols::COVERAGE.into());
        // The functions the unit ran in a changed file, and the blob they were read from.
        let ran = |r: &Value| -> Result<Option<(String, String, Value)>> {
            if !covered || r.get("kind") != Some(&"changed".into()) {
                return Ok(None);
            }
            let path = r.field("path")?.string()?;
            let (Some(ran), Some(entry)) = (
                unit.get("symbols").and_then(|s| s.get(path)),
                bundle.field("tracked")?.get(path),
            ) else {
                return Ok(None);
            };
            let entry = entry.array()?;
            let mode = entry.first().ok_or("Missing tracked mode")?.string()?;
            if !same_source_mode(work.entries.get(path), mode) {
                return Ok(None);
            }
            let oid = entry.get(1).ok_or("Missing tracked identity")?.string()?;
            Ok(Some((path.to_owned(), oid.to_owned(), ran.clone())))
        };
        let candidates = if since.is_some() {
            reasons.iter().chain(&since_only).cloned().collect()
        } else {
            vec![]
        };
        for r in reasons {
            if let Some((path, oid, ran)) = ran(&r)? {
                let ctx = symbols::Context {
                    work,
                    root: &settings.root,
                    path: &path,
                    loaded: &loaded,
                };
                if same_code(dir, &mut versions, &mut tables, &ctx, &oid, &ran)? {
                    functions.push(path);
                    continue;
                }
            }
            kept.push(r);
        }
        let mut affected = Vec::new();
        // What differs from the record but not from the commit is not this change's doing. A unit whose
        // record still holds passes with the change, so nothing in it can be affected.
        if let Some(since) = since.as_deref_mut().filter(|_| !kept.is_empty()) {
            for r in candidates {
                let Some(path) = r.get("path").map(Value::string).transpose()? else {
                    continue;
                };
                if !since.before.contains_key(path) {
                    continue;
                }
                if let (Some((path, _, ran)), Some(old)) = (ran(&r)?, since.version(path)) {
                    let ctx = symbols::Context {
                        work,
                        root: &settings.root,
                        path: &path,
                        loaded: &loaded,
                    };
                    if tables.unaffected(&ctx, old, &ran)? {
                        continue;
                    }
                }
                affected.push(r);
            }
        }
        affected.truncate(10);
        kept.truncate(10);
        decisions.insert(
            name.clone(),
            Decision {
                reasons: kept,
                affected,
                functions,
                proof: None,
                signers: current.signers(name),
                prior: Some((
                    bundle.field("commit")?.clone(),
                    unit.get("seconds")
                        .filter(|s| s.truthy())
                        .cloned()
                        .unwrap_or(0u64.into()),
                )),
            },
        );
    }
    Ok(decisions)
}
