use super::Result;
use crate::{files, git::Repo, json::Value, json_paths as paths, merge_tree::os};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub struct Entry {
    pub mode: String,
    pub kind: String,
    pub oid: Value,
}
impl Entry {
    /// Directory enumeration reveals the kind without opening the entry.
    pub fn listing_kind(&self) -> char {
        match self.kind.as_str() {
            "tree" => 'd',
            "commit" => 'g',
            _ if self.mode == "120000" => 'l',
            _ => 'f',
        }
    }
}
pub fn child(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.into()
    } else {
        format!("{dir}/{name}")
    }
}
pub struct Workspace {
    pub commit: String,
    pub entries: BTreeMap<String, Entry>,
    pub children: BTreeMap<String, Vec<String>>,
    pub workdir: Option<PathBuf>,
    listings: BTreeMap<String, (String, String)>,
}
impl Workspace {
    pub fn new(repo: &Repo, revision: &str, workdir: Option<&Path>) -> Result<Self> {
        let commit = repo.text(
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{revision}^{{commit}}"),
            ],
            None,
        )?;
        let oid = repo.text(&["rev-parse", &format!("{commit}^{{tree}}")], None)?;
        let mut entries = BTreeMap::from([(
            String::new(),
            Entry {
                mode: "040000".into(),
                kind: "tree".into(),
                oid: Value::String(oid),
            },
        )]);
        let rows = repo.bytes(&["ls-tree", "-r", "-t", "-z", "--full-tree", &commit], None)?;
        for row in rows.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let mut parts = row.splitn(2, |b| *b == b'\t');
            let meta = std::str::from_utf8(parts.next().unwrap())
                .map_err(|e| e.to_string())?
                .split_whitespace()
                .collect::<Vec<_>>();
            let [mode, kind, oid] = meta.as_slice() else {
                return Err("Invalid ls-tree entry".into());
            };
            let path = paths::path_key(parts.next().ok_or("Missing Git path")?);
            entries.insert(
                path,
                Entry {
                    mode: (*mode).into(),
                    kind: (*kind).into(),
                    oid: (*oid).into(),
                },
            );
        }
        if let Some(path) = workdir {
            let work = Repo::new(path)?;
            if work.text(&["rev-parse", "HEAD", "--show-prefix"], None)? != commit {
                return Err("Use the root of the checkout at the traced commit".into());
            }
            if !work
                .bytes(
                    // A root container must not replace the runner-owned index
                    // just to check whether tracked files changed.
                    &[
                        "--no-optional-locks",
                        "status",
                        "--porcelain",
                        "-z",
                        "--untracked-files=no",
                    ],
                    None,
                )?
                .is_empty()
            {
                return Err("Tracked files differ from the commit; use a clean checkout".into());
            }
            // Status can hide skipped and assumed-unchanged files. Inspect
            // every index entry, even outside the selected test list.
            let data = work.bytes(
                &[
                    "--no-optional-locks",
                    "ls-files",
                    "-v",
                    "--cached",
                    "--others",
                    "-z",
                ],
                None,
            )?;
            let expected = entries.values().filter(|e| e.kind != "tree").count();
            let mut tracked = 0;
            let mut rows = data.split(|b| *b == 0);
            if rows.next_back() != Some(&[][..]) {
                return Err("Incomplete Git index listing".into());
            }
            for row in rows {
                if row.starts_with(b"H ") {
                    tracked += 1;
                    continue;
                }
                let raw = row.strip_prefix(b"? ").ok_or(
                    "Use a full checkout without skip-worktree or assume-unchanged entries",
                )?;
                let name = paths::path_key(raw);
                let mut path = name.as_str();
                let mut kind = "blob";
                while !path.is_empty() && !entries.contains_key(path) {
                    entries.insert(
                        path.into(),
                        Entry {
                            mode: "untracked".into(),
                            kind: kind.into(),
                            oid: Value::Null,
                        },
                    );
                    path = path.rsplit_once('/').map_or("", |(p, _)| p);
                    kind = "tree";
                }
            }
            if tracked != expected {
                return Err("Incomplete Git index listing".into());
            }
        }
        let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for p in entries.keys().filter(|s| !s.is_empty()) {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
            children.entry(dir.into()).or_default().push(name.into());
        }
        for v in children.values_mut() {
            v.sort_by(|a, b| paths::compare(a, b));
        }
        Ok(Self {
            commit,
            entries,
            children,
            listings: BTreeMap::new(),
            workdir: workdir.map(Path::to_owned),
        })
    }
    fn kind(&self, name: &str) -> Result<char> {
        let entry = &self.entries[name];
        if entry.mode == "untracked" && entry.kind != "tree" {
            let root = self.workdir.as_ref().ok_or("Missing checkout")?;
            let file = root.join(path(name)?);
            let meta = std::fs::symlink_metadata(&file).map_err(|e| files::error(&file, e))?;
            if meta.is_symlink() {
                return Ok('l');
            }
            if !meta.is_file() {
                return Err(format!("Unsupported directory entry: {name}"));
            }
        }
        Ok(entry.listing_kind())
    }
    pub fn listing(&mut self, dir: &str) -> Result<(&str, &str)> {
        if !self.listings.contains_key(dir) {
            let names = self
                .children
                .get(dir)
                .map(Vec::as_slice)
                .unwrap_or_default();
            // Keep one ASCII kind per child in the same order as the name digest.
            let kinds = names
                .iter()
                .map(|n| self.kind(&child(dir, n)))
                .collect::<Result<String>>()?;
            self.listings
                .insert(dir.into(), (paths::listing_digest(names)?, kinds));
        }
        let (digest, kinds) = &self.listings[dir];
        Ok((digest, kinds))
    }
}
pub fn path(s: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(os(&paths::bytes(s)?)?))
}
pub use super::digests::file as digest;
pub fn save(path: &Path, v: &Value) -> Result<()> {
    files::replace(path, format!("{}\n", paths::sorted(v, true)).as_bytes())
        .map_err(|e| files::error(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checking_the_workspace_leaves_the_git_index_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let repo = Repo::new(dir).unwrap();
        repo.text(&["init", "-q"], None).unwrap();
        std::fs::write(dir.join("input"), "sample").unwrap();
        repo.text(&["add", "input"], None).unwrap();
        repo.text(
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "input",
            ],
            None,
        )
        .unwrap();
        let index = dir.join(".git/index");
        std::fs::remove_file(&index).unwrap();
        repo.text(&["read-tree", "HEAD"], None).unwrap();
        let before = std::fs::read(&index).unwrap();
        Workspace::new(&repo, "HEAD", Some(dir)).unwrap();
        assert_eq!(before, std::fs::read(&index).unwrap());
        std::fs::write(dir.join("input"), "changed").unwrap();
        assert!(Workspace::new(&repo, "HEAD", Some(dir)).is_err());
    }
}
