use super::{
    glob::Pattern,
    workspace::{self, Workspace},
    Result,
};
use crate::{
    json::{object, Value},
    json_paths as paths, sha256,
};
use std::collections::{BTreeMap, BTreeSet};

pub fn strings(v: &Value) -> Result<Vec<&str>> {
    v.array()?.iter().map(Value::string).collect()
}
fn items(v: &Value) -> Result<Vec<(&String, &Value)>> {
    let mut out = v.object()?.iter().collect::<Vec<_>>();
    out.sort_unstable_by(|a, b| paths::compare(a.0, b.0));
    Ok(out)
}
pub fn reason(kind: &str, key: &str, v: Value) -> Value {
    object([("kind", kind.into()), (key, v)])
}
fn path_reason(kind: &str, name: &str) -> Value {
    reason(kind, "path", name.into())
}
pub fn environment(ignore: &[Pattern]) -> BTreeMap<String, Value> {
    std::env::vars_os()
        .filter_map(|(k, v)| {
            let name = paths::path_key(k.as_encoded_bytes());
            (!ignore.iter().any(|p| p.matches(&name)))
                .then(|| (name, Value::String(sha256::hex(v.as_encoded_bytes()))))
        })
        .collect()
}
/// A name missing today could have been present but ignored during recording.
/// Match patterns literally. Testing one glob against another cannot establish
/// that it covers all the names the earlier run left out.
pub fn covers_ignored_environment(v: &Value, ignore: &[String]) -> bool {
    let Some(previous) = v.get("ignored_environment").and_then(|v| strings(v).ok()) else {
        return false;
    };
    previous
        .iter()
        .all(|&old| ignore.iter().any(|p| p == old || p == "*"))
}
pub fn environment_changes(v: &Value) -> Result<Vec<Value>> {
    filtered_environment_changes(v, &[])
}
pub fn filtered_environment_changes(v: &Value, extra: &[Pattern]) -> Result<Vec<Value>> {
    let ignore = strings(v.field("ignored_environment")?)?
        .into_iter()
        .map(Pattern::new)
        .collect::<Vec<_>>();
    let mut now = environment(&ignore);
    now.retain(|k, _| !extra.iter().any(|p| p.matches(k)));
    let prior = v.field("environment")?.object()?;
    let mut names = now.keys().chain(prior.keys()).collect::<Vec<_>>();
    names.sort_unstable_by(|a, b| paths::compare(a, b));
    names.dedup();
    Ok(names
        .into_iter()
        .filter(|s| !extra.iter().any(|p| p.matches(s)) && now.get(*s) != prior.get(*s))
        .map(|s| reason("environment", "name", s.as_str().into()))
        .collect())
}

pub fn stem(name: &str) -> &str {
    name.split('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
}
pub fn resolution_key(name: &str) -> Option<&str> {
    for suffix in [
        ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".node", ".d.ts",
    ] {
        if let Some(s) = name.strip_suffix(suffix).filter(|s| !s.is_empty()) {
            return Some(s);
        }
    }
    if [
        ".tsbuildinfo",
        ".log",
        ".map",
        ".lock",
        ".orig",
        ".rej",
        ".swp",
        ".tmp",
        ".md",
    ]
    .iter()
    .any(|s| name.ends_with(s))
    {
        None
    } else {
        Some(stem(name))
    }
}
pub fn under(p: &str, dir: &str) -> bool {
    p == dir
        || p.strip_prefix(dir.trim_end_matches('/'))
            .is_some_and(|s| s.starts_with('/'))
}
pub const MACHINE_LOCAL: [&str; 4] = [
    "/etc/hosts",
    "/etc/hostname",
    "/etc/resolv.conf",
    "/var/cache/fontconfig",
];
/// New names can shift positions. Compare kinds by name for surviving entries.
fn kinds_match(
    v: &Value,
    bundle: &Value,
    work: &mut Workspace,
    dir: &str,
    digest: &str,
    same_names: bool,
) -> Result<bool> {
    let before = bundle.get("listing_children").and_then(|m| m.get(dir));
    let Some(tags) = v.get("listing_kinds").and_then(|m| m.get(dir)) else {
        // An older record proves a kind only if it tracked the child directly.
        let Some(before) = before else {
            return Ok(false);
        };
        let names = strings(before)?;
        if paths::listing_digest(&names)? != digest {
            return Ok(false);
        }
        for n in names {
            let child = workspace::child(dir, n);
            let Some(expected) = v.field("tracked")?.get(&child) else {
                return Ok(false);
            };
            let [mode, _] = expected.array()? else {
                return Ok(false);
            };
            if !work
                .entries
                .get(&child)
                .is_some_and(|e| mode.string() == Ok(e.mode.as_str()))
            {
                return Ok(false);
            }
        }
        return Ok(true);
    };
    let tags = tags.string()?;
    let (_, current) = work.listing(dir)?;
    if same_names {
        return Ok(tags == current);
    }
    let Some(before) = before else {
        return Ok(false);
    };
    let names = strings(before)?;
    if !tags.is_ascii() || tags.len() != names.len() {
        return Ok(false);
    }
    let old = names
        .into_iter()
        .zip(tags.bytes())
        .collect::<BTreeMap<_, _>>();
    let current = current.to_owned();
    Ok(work
        .children
        .get(dir)
        .into_iter()
        .flatten()
        .zip(current.bytes())
        .all(|(n, k)| old.get(n.as_str()).is_none_or(|&prev| prev == k)))
}
fn listing_matters(
    v: &Value,
    bundle: &Value,
    dir: &str,
    kids: Option<&Vec<String>>,
) -> Result<bool> {
    let nested = |key: &str| v.get(key).and_then(|m| m.get(dir));
    let Some(before) = bundle.get("listing_children").and_then(|v| v.get(dir)) else {
        return Ok(true);
    };
    let keys = nested("listing_keys");
    let Some(lookups) = keys.or_else(|| nested("listing_lookups")) else {
        return Ok(true);
    };
    if let Some(enumerated) = v.get("enumerated") {
        if strings(enumerated)?.contains(&dir) {
            return Ok(true);
        }
    }
    let before = strings(before)?.into_iter().collect::<BTreeSet<_>>();
    let after = kids
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let lookups = strings(lookups)?.into_iter().collect::<BTreeSet<_>>();
    for &name in before.symmetric_difference(&after) {
        if matches!(
            name,
            "package.json"
                | "tsconfig.json"
                | "jsconfig.json"
                | "node_modules"
                | "__init__.py"
                | "conftest.py"
        ) {
            return Ok(true);
        }
        let k = resolution_key(name);
        if keys.is_some() {
            if lookups.contains(name) || k.is_some_and(|s| lookups.contains(s)) {
                return Ok(true);
            }
        } else if k.is_some() && lookups.contains(stem(name)) {
            return Ok(true);
        }
    }
    Ok(false)
}
pub struct Options {
    pub env: bool,
    pub host: bool,
    pub allow_network: bool,
    pub names: bool,
}
// Older detached traces used a fresh clone. An old in-place trace
// may have observed a different set of files at the same commit.
pub fn checkout_evidence(record: &Value) -> bool {
    match record.get("in_place") {
        Some(Value::Bool(false)) => true,
        Some(Value::Bool(true)) => record.get("index_checked") == Some(&Value::Bool(true)),
        _ => false,
    }
}
pub fn compare(v: &Value, work: &mut Workspace, opt: &Options) -> Result<Vec<Value>> {
    compare_unit(v, v, work, opt)
}
pub fn compare_unit(
    v: &Value,
    bundle: &Value,
    work: &mut Workspace,
    opt: &Options,
) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    if !checkout_evidence(bundle) {
        out.push(object([("kind", "unchecked_index".into())]));
    }
    for d in v.field("incomplete")?.array()? {
        out.push(reason("incomplete", "detail", d.clone()));
    }
    if v.field("network")?.truthy() && !opt.allow_network {
        out.push(reason(
            "network",
            "detail",
            "the job opened network connections".into(),
        ));
    }
    let different = v.field("commit")?.string()? != work.commit;
    if v.field("reads_git_metadata")?.truthy() && different {
        let meta = v
            .get("git_metadata")
            .filter(|x| x.truthy())
            .map(Value::array)
            .transpose()?
            .unwrap_or_default();
        out.push(object([
            ("kind", "revision".into()),
            (
                "detail",
                "the job read Git metadata of its own checkout".into(),
            ),
            (
                "paths",
                Value::Array(meta.iter().take(5).cloned().collect()),
            ),
        ]));
    }
    if let Some(fields) = v.get("git_static").filter(|x| x.truthy()) {
        for (name, d) in items(fields)? {
            if let Some(root) = &work.workdir {
                if workspace::digest(&root.join(workspace::path(name)?)) != d.string()? {
                    out.push(path_reason("changed", name));
                }
            } else if different {
                out.push(object([
                    ("kind", "revision".into()),
                    (
                        "detail",
                        "the job looked at the checkout's Git directory".into(),
                    ),
                    ("paths", Value::Array(vec![name.as_str().into()])),
                ]));
                break;
            }
        }
    }
    for (name, expected) in items(v.field("tracked")?)? {
        let [mode, oid] = expected.array()? else {
            return Err("Expected tracked mode and object ID".into());
        };
        if !work
            .entries
            .get(name)
            .is_some_and(|e| mode.string() == Ok(e.mode.as_str()) && e.oid == *oid)
        {
            out.push(path_reason("changed", name));
        }
    }
    for name in strings(v.field("directories")?)? {
        if !work.entries.get(name).is_some_and(|e| e.kind == "tree") {
            out.push(path_reason("changed", name));
        }
    }
    for (name, d) in items(v.field("listings")?)? {
        if !work.entries.contains_key(name) {
            continue;
        }
        let same_names = work.listing(name)?.0 == d.string()?;
        if (!same_names
            && (!opt.names || listing_matters(v, bundle, name, work.children.get(name))?))
            || !kinds_match(v, bundle, work, name, d.string()?, same_names)?
        {
            out.push(path_reason("listing", name));
        }
    }
    for name in strings(v.field("absent")?)? {
        if work.entries.contains_key(name) {
            out.push(path_reason("appeared", name));
        }
    }
    for (name, d) in items(v.field("untracked")?)? {
        if let Some(root) = &work.workdir {
            if workspace::digest(&root.join(workspace::path(name)?)) != d.string()? {
                out.push(path_reason("changed", name));
            }
        } else {
            out.push(path_reason("untracked", name));
        }
    }
    if opt.env {
        out.extend(environment_changes(v)?);
    }
    if opt.host {
        for (name, d) in items(v.field("external")?)? {
            if !MACHINE_LOCAL.iter().any(|p| under(name, p))
                && workspace::digest(&workspace::path(name)?) != d.string()?
            {
                out.push(path_reason("host", name));
            }
        }
    }
    Ok(out)
}
