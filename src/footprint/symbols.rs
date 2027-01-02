//! Apply a unit's LCOV evidence only when the code and imports it used are unchanged.
use super::{
    compare::strings,
    glob::Pattern,
    workspace::{self, Workspace},
    Result,
};
use crate::{
    json::{self, Value},
    json_paths as paths, readers,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};
type Map = BTreeMap<String, Value>;
const IMPORTS: &str = " imports";
const BINDINGS: &str = " bindings";
const EXT: &[&str] = &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];
fn textset(v: &Value) -> Result<BTreeSet<String>> {
    Ok(strings(v)?.into_iter().map(str::to_owned).collect())
}
fn arr(v: BTreeSet<String>) -> Value {
    Value::Array(v.into_iter().map(Value::String).collect())
}
fn normal(path: &str) -> String {
    let mut out = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => (),
            ".." if !out.is_empty() => {
                out.pop();
            }
            _ => out.push(p),
        }
    }
    out.join("/")
}
fn javascript(p: &str) -> bool {
    EXT.iter().any(|s| p.ends_with(s))
}
fn resolve(work: &Workspace, importer: &str, source: &str) -> Option<String> {
    if !source.starts_with(['.', '/']) {
        return None;
    }
    let parent = importer.rsplit_once('/').map_or("", |(folder, _)| folder);
    let base = if source.starts_with('/') {
        normal(source)
    } else {
        normal(&format!("{parent}/{source}"))
    };
    let mut candidates = [
        "",
        ".ts",
        ".tsx",
        ".mts",
        ".cts",
        ".js",
        ".jsx",
        ".mjs",
        ".cjs",
        "/index.ts",
        "/index.tsx",
        "/index.js",
        "/index.mjs",
    ]
    .into_iter()
    .map(|end| format!("{base}{end}"))
    .collect::<Vec<_>>();
    for (ext, alts) in [
        (".js", &[".ts", ".tsx"][..]),
        (".jsx", &[".tsx"]),
        (".mjs", &[".mts"]),
        (".cjs", &[".cts"]),
    ] {
        if let Some(stem) = base.strip_suffix(ext) {
            candidates.extend(alts.iter().map(|s| format!("{stem}{s}")));
        }
    }
    candidates.into_iter().find(|s| {
        (javascript(s) || s.ends_with(".json"))
            && work.entries.get(s).is_some_and(|e| e.kind == "blob")
    })
}
fn parse(path: &str, bytes: &[u8]) -> Option<Value> {
    let suffix = &path[path.rfind('.')?..];
    let v = readers::symbols::table(bytes, suffix)?;
    let mut table = paths::parse(json::pretty(&v).as_bytes()).ok()?;
    let stamp = binding_digest(&table).ok()?;
    let Value::Object(fields) = &mut table else {
        return None;
    };
    fields.insert(BINDINGS.into(), stamp);
    Some(table)
}
/// The digests of one version of a file, as a record of a passing unit keeps them.
pub fn version(path: &str, bytes: &[u8]) -> Option<Value> {
    digests(&parse(path, bytes).filter(|_| javascript(path))?).ok()
}
#[derive(Default)]
pub struct Tables {
    data: BTreeMap<String, Option<Value>>,
}
impl Tables {
    fn table(&mut self, root: &Path, path: &str) -> Option<&Value> {
        self.data
            .entry(path.into())
            .or_insert_with(|| {
                if !javascript(path) {
                    return None;
                }
                parse(
                    path,
                    &fs::read(root.join(workspace::path(path).ok()?)).ok()?,
                )
            })
            .as_ref()
    }
    fn inert(
        &mut self,
        root: &Path,
        work: &Workspace,
        path: &str,
        loaded: &BTreeSet<String>,
        strict: bool,
    ) -> Result<bool> {
        let mut stack = vec![path.to_owned()];
        let mut seen = BTreeSet::new();
        while let Some(p) = stack.pop() {
            if !seen.insert(p.clone()) || (!strict && loaded.contains(&p)) || p.ends_with(".json") {
                continue;
            }
            let Some(table) = self.table(root, &p) else {
                return Ok(false);
            };
            if !table.field("pure")?.truthy() {
                return Ok(false);
            }
            for dep in strings(table.field("deps")?)? {
                if dep.starts_with("node:") || dep.starts_with("bun:") {
                    continue;
                }
                let Some(target) = resolve(work, &p, dep) else {
                    return Ok(false);
                };
                stack.push(target);
            }
        }
        Ok(true)
    }
    fn harmless(
        &mut self,
        ctx: &Context,
        source: &str,
        added: Option<&BTreeSet<String>>,
    ) -> Result<bool> {
        if source.starts_with("node:") || source.starts_with("bun:") {
            return Ok(true);
        }
        let Some(target) = resolve(ctx.work, ctx.path, source) else {
            return Ok(false);
        };
        if let Some(names) = added.filter(|_| javascript(&target)) {
            let Some(t) = self.table(ctx.root, &target) else {
                return Ok(false);
            };
            if !t.field("star")?.truthy() {
                let exports = textset(t.field("exports")?)?;
                if names.iter().any(|n| n != "*" && !exports.contains(n)) {
                    return Ok(false);
                }
            }
        }
        self.inert(ctx.root, ctx.work, &target, ctx.loaded, added.is_none())
    }
    pub fn unaffected(&mut self, ctx: &Context, recorded: &Value, ran: &Value) -> Result<bool> {
        let Some(current) = self.table(ctx.root, ctx.path) else {
            return Ok(false);
        };
        let symbols = current.field("symbols")?.object()?;
        let before = recorded.get(IMPORTS);
        let mut ran = textset(ran)?;
        if !ran.remove(BINDINGS)
            || !ran.contains("")
            || current.field("star")?.truthy()
            || recorded.get(BINDINGS) != Some(current.field(BINDINGS)?)
        {
            return Ok(false);
        }
        for n in &ran {
            let Some(old) = recorded.get(n) else {
                return Ok(false);
            };
            let now = if n.is_empty() && before.is_none() {
                current
                    .get("legacy")
                    .or_else(|| symbols.get("").and_then(|s| s.get("digest")))
            } else {
                symbols.get(n).and_then(|s| s.get("digest"))
            };
            if Some(old) != now {
                return Ok(false);
            }
        }
        let Some(old) = before else { return Ok(true) };
        let after = bindings(current)?;
        let old = old.object()?;
        if *old == after {
            return Ok(true);
        }
        let locals = |m: &Map| -> Result<BTreeMap<String, (String, Value)>> {
            let mut out = BTreeMap::new();
            for (src, b) in m {
                for (local, name) in b.object()? {
                    out.insert(local.clone(), (src.clone(), name.clone()));
                }
            }
            Ok(out)
        };
        let (prev, next) = (locals(old)?, locals(&after)?);
        for name in &ran {
            if let Some(ids) = symbols.get(name).and_then(|s| s.get("ids")) {
                if strings(ids)?
                    .iter()
                    .any(|&local| prev.get(local) != next.get(local))
                {
                    return Ok(false);
                }
            }
        }
        for source in old.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            if let Some(new) = after.get(source) {
                if old.get(source) == Some(new) {
                    continue;
                }
                let values = |entry: Option<&Value>| -> Result<BTreeSet<String>> {
                    entry
                        .map(|v| {
                            v.object()?
                                .values()
                                .map(|s| s.string().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_else(|| Ok(BTreeSet::new()))
                };
                let added = values(Some(new))?
                    .difference(&values(old.get(source))?)
                    .cloned()
                    .collect();
                if !self.harmless(ctx, source, Some(&added))? {
                    return Ok(false);
                }
            } else if !self.harmless(ctx, source, None)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
pub struct Context<'a> {
    pub work: &'a Workspace,
    pub root: &'a Path,
    pub path: &'a str,
    pub loaded: &'a BTreeSet<String>,
}
fn bindings(t: &Value) -> Result<Map> {
    t.field("imports")?
        .object()?
        .iter()
        .map(|(k, v)| Ok((k.clone(), v.field("bindings")?.clone())))
        .collect()
}
// Named declarations can capture existing calls, and module consumers can
// observe export names without invoking their implementations. Match the
// length-prefixed UTF-8 representation in line_coverage.py.
fn binding_digest(t: &Value) -> Result<Value> {
    let mut digest = crate::sha256::Sha256::new();
    let symbols = t.field("symbols")?.object()?;
    let mut exports = strings(t.field("exports")?)?;
    exports.sort_unstable();
    let names = symbols.keys().map(String::as_str).collect::<Vec<_>>();
    for group in [names, exports] {
        for name in group {
            digest.update(&(name.len() as u64).to_be_bytes());
            digest.update(name.as_bytes());
        }
        digest.update(&[0xff]);
    }
    digest.update(&[u8::from(t.field("star")?.truthy())]);
    Ok(Value::String(digest.hex()))
}
pub(super) fn digests(t: &Value) -> Result<Value> {
    let mut out: Map = t
        .field("symbols")?
        .object()?
        .iter()
        .map(|(n, s)| Ok((n.clone(), s.field("digest")?.clone())))
        .collect::<Result<_>>()?;
    if t.get("imports").is_some() {
        out.insert(IMPORTS.into(), Value::Object(bindings(t)?));
    }
    out.insert(BINDINGS.into(), binding_digest(t)?);
    Ok(Value::Object(out))
}
pub(super) const COVERAGE: &str = "single-open-v3";
type Hits = BTreeMap<i64, bool>;

// Join aliases before deciding whether a line ran. A partial report cannot
// establish that any function was unobserved.
fn lcov(text: &str, cwd: &str, prefix: &str) -> Option<BTreeMap<String, Hits>> {
    let mut files = BTreeMap::new();
    let mut current = None;
    for line in text.lines() {
        if let Some(src) = line.strip_prefix("SF:") {
            if current.is_some() || src.is_empty() || src.trim() != src {
                return None;
            }
            let path = if src.starts_with('/') {
                let key = paths::path_key(normal(src).as_bytes());
                key.strip_prefix(prefix)?.to_owned()
            } else {
                paths::path_key(normal(&format!("{cwd}/{src}")).as_bytes())
            };
            current = Some(files.entry(path).or_insert_with(Hits::new));
        } else if line == "end_of_record" {
            current.take()?;
        } else if let Some(data) = line.strip_prefix("DA:") {
            let mut parts = data.split(',');
            let mut number = || {
                let s = parts.next()?;
                if s.len() > 19 || !s.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                s.parse::<i64>().ok()
            };
            let n = number()?;
            if n == 0 {
                return None;
            }
            *current.as_mut()?.entry(n).or_default() |= number()? > 0;
        }
    }
    current.is_none().then_some(files)
}

fn dependencies(t: &Value, hits: &Hits) -> Result<Value> {
    let mut required = BTreeSet::from([String::new()]);
    for (name, span) in t.field("symbols")?.object()? {
        let start = span.field("start")?.number()? as i64;
        let end = span.field("end")?.number()? as i64;
        // LCOV has no columns. A hit on a shared line can belong to any
        // enclosing function, including one returning on its first line.
        let mut lines = hits.range(start..=end);
        if lines.next().is_none_or(|(_, hit)| *hit) || lines.any(|(_, hit)| *hit) {
            required.insert(name.clone());
        }
    }
    Ok(arr(required))
}
pub fn records(
    root: &Path,
    cwd: &str,
    bundle: &mut Value,
    coverage: &BTreeMap<String, std::path::PathBuf>,
    patterns: &[Pattern],
    single_opens: &BTreeMap<String, BTreeSet<String>>,
) -> Result<Map> {
    let units = bundle.field("units")?.object()?;
    let mut needed = BTreeSet::new();
    for path in single_opens.values().flatten() {
        if javascript(path) && patterns.iter().any(|p| p.matches(path)) {
            needed.insert(path.to_owned());
        }
    }
    let prefix = format!(
        "{}/",
        paths::path_key(root.as_os_str().as_encoded_bytes()).trim_start_matches('/')
    );
    let mut tables = Tables::default();
    let mut kept = BTreeMap::new();
    for (name, unit) in units {
        if unit.field("exit_code")? != &0u64.into() {
            continue;
        }
        let (Some(report), Some(opened)) = (coverage.get(name), single_opens.get(name)) else {
            continue;
        };
        if !report.is_file() {
            continue;
        }
        let Ok(data) = std::fs::read_to_string(report) else {
            continue;
        };
        let Some(hits) = lcov(&data, cwd, &prefix) else {
            continue;
        };
        let mut symbols = Map::new();
        for path in strings(unit.field("tracked")?)? {
            if needed.contains(path) && opened.contains(path) {
                if let (Some(lines), Some(t)) = (hits.get(path), tables.table(root, path)) {
                    if !lines.is_empty() && !t.field("star")?.truthy() {
                        let mut required = textset(&dependencies(t, lines)?)?;
                        required.insert(BINDINGS.into());
                        symbols.insert(path.into(), arr(required));
                    }
                }
            }
        }
        if !symbols.is_empty() {
            kept.insert(name.clone(), Value::Object(symbols));
        }
    }
    let tracked = bundle.field("tracked")?.object()?;
    let mut versions = Map::new();
    for p in needed {
        if let (Some(t), Some(entry)) = (tables.table(root, &p), tracked.get(&p)) {
            let oid = entry
                .array()?
                .get(1)
                .ok_or("Missing blob identity")?
                .string()?;
            versions.insert(oid.into(), digests(t)?);
        }
    }
    let Value::Object(b) = bundle else {
        return Err("Expected unit footprint bundle".into());
    };
    let Some(Value::Object(units)) = b.get_mut("units") else {
        return Err("Expected footprint units".into());
    };
    for (n, s) in kept {
        if let Some(Value::Object(u)) = units.get_mut(&n) {
            u.insert("symbols".into(), s);
            u.insert("symbol_coverage".into(), COVERAGE.into());
        }
    }
    Ok(versions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_digest_matches_python_for_unicode_and_nested_names() {
        let t = paths::parse(
            r#"{"symbols":{"":{},"cost":{},"a/b":{},"café":{}},"exports":["cost","café"],"star":false}"#
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            binding_digest(&t).unwrap().string().unwrap(),
            "3d1bc00bc6e80060c32db52fdfdfc11d04387b9d256f2e4e3758dd097f73d11b"
        );
    }

    #[test]
    fn shared_boundaries_and_missing_lines_stay_dependencies() {
        let table = paths::parse(
            br#"{"symbols":{
            "p":{"start":1,"end":8},"p/a":{"start":2,"end":4},
            "p/b":{"start":4,"end":6},"missing":{"start":10,"end":12},
            "cold":{"start":14,"end":16}}}"#,
        )
        .unwrap();
        let hits = Hits::from([
            (1, false),
            (3, false),
            (4, true),
            (5, false),
            (7, false),
            (15, false),
        ]);
        assert_eq!(
            dependencies(&table, &hits).unwrap(),
            paths::parse(br#"["","missing","p","p/a","p/b"]"#).unwrap()
        );
    }

    #[test]
    fn lcov_combines_aliases_and_rejects_incomplete_reports() {
        let a = "SF:../lib.ts\nDA:1,1,checksum\nend_of_record\n";
        let b = "SF:/repo/lib.ts\nDA:1,0\nDA:2,1\nend_of_record\n";
        for text in [format!("{a}{b}"), format!("{b}{a}")] {
            let files = lcov(&text, "web", "repo/").unwrap();
            assert_eq!(files["lib.ts"], Hits::from([(1, true), (2, true)]));
        }
        for suffix in [
            "SF:lib.ts\nDA:1,1\n",
            "DA:1,0\n",
            "SF:a\nSF:b\nend_of_record\n",
            "SF:a\nDA:0,1\nend_of_record\n",
            "SF:a\nDA:2,-1\nend_of_record\n",
            "SF:a\nDA:2,9223372036854775808\nend_of_record\n",
        ] {
            assert!(lcov(&format!("{a}{suffix}"), "web", "repo/").is_none());
        }
    }
}
