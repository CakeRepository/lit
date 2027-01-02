use super::*;
use std::io::{BufRead, BufReader};
use std::path::Component;

pub(super) fn entry_kind(kind: fs::FileType) -> Result<char> {
    if kind.is_symlink() {
        Ok('l')
    } else if kind.is_dir() {
        Ok('d')
    } else if kind.is_file() {
        Ok('f')
    } else {
        Err("Unsupported .NET directory entry".into())
    }
}

// Names may contain newlines. Older output listings conflated links with
// files, and older repository listings omitted kinds altogether.
pub(super) fn listing(mut entries: Vec<String>) -> Value {
    entries.sort_unstable();
    let digest = sha256::hex(entries.join("\0").as_bytes());
    Value::String(format!("dir:v2:{digest}"))
}

/// A content read subsumes stat only if it also preserves the observable metadata.
fn repository_file(path: &Path, opened: bool) -> Result<Value> {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let mut info = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return Ok("missing".into()),
        Err(e) => return Err(io(e)),
    };
    let mut prefix = String::new();
    if info.is_symlink() {
        // Keep the literal target even for a dangling link or another spelling of the same path.
        let target = fs::read_link(path).map_err(io)?;
        let digest = sha256::hex(target.as_os_str().as_encoded_bytes());
        prefix = format!("link:v1:{digest}:");
        info = match fs::metadata(path) {
            Ok(info) => info,
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => {
                return Ok(Value::String(format!("{prefix}missing")));
            }
            Err(e) => return Err(io(e)),
        };
    }
    if info.is_dir() {
        return Ok(Value::String(format!("{prefix}dir")));
    }
    if !info.is_file() {
        return Err(format!("Unsupported .NET file input: {}", path.display()));
    }
    #[cfg(unix)]
    let mode = std::os::unix::fs::MetadataExt::mode(&info) & 0o7777;
    #[cfg(not(unix))]
    let mode = 0;
    let mut signature = format!("{prefix}file:v2:{mode:o}:{}", info.len());
    if opened {
        signature.push(':');
        signature.push_str(file_hash(path)?.string()?);
    }
    Ok(Value::String(signature))
}

/// Tracked directory entries are compared even when the checkout gained an untracked file.
pub(super) struct Inputs<'a> {
    root: &'a Path,
    output: &'a Path,
    tracked: BTreeSet<String>,
    dirs: BTreeMap<String, BTreeSet<String>>,
    content: &'a Map,
}

impl<'a> Inputs<'a> {
    pub fn new(repo: &'a Repo, output: &'a Path, content: &'a Map) -> Result<Self> {
        let raw = repo.bytes(&["ls-files", "-z"], None)?;
        let tracked = std::str::from_utf8(&raw)
            .map_err(io)?
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        let mut dirs = BTreeMap::from([(String::new(), BTreeSet::new())]);
        for name in &tracked {
            let mut prefix = String::new();
            for part in name.split('/') {
                dirs.entry(prefix.clone()).or_default().insert(part.into());
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
            }
        }
        Ok(Self {
            root: repo.path(),
            output,
            tracked,
            dirs,
            content,
        })
    }
    pub fn digest(&self, key: &str) -> Result<Value> {
        let (kind, rel) = key.split_once(':').ok_or("Invalid .NET input record")?;
        if Path::new(rel)
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err("Invalid .NET input path".into());
        }
        let p = self.root.join(rel);
        Ok(match kind {
            "out-absent" if self.content.contains_key(rel) => "present".into(),
            "out-absent" => "missing".into(),
            "out" => self.content.get(rel).cloned().unwrap_or("missing".into()),
            "repo" | "stat" => repository_file(&p, kind == "repo")?,
            "dir" if p.is_dir() => {
                let mut entries = Vec::new();
                if let Some(names) = self.dirs.get(rel) {
                    for child in fs::read_dir(&p).map_err(io)? {
                        let child = child.map_err(io)?;
                        let name = child.file_name();
                        // Tracked names were validated as UTF-8 when building the index.
                        if let Some(name) = name.to_str().filter(|n| names.contains(*n)) {
                            let kind = entry_kind(child.file_type().map_err(io)?)?;
                            entries.push(format!("{kind}{name}"));
                        }
                    }
                }
                listing(entries)
            }
            "absent" if p.exists() || p.is_symlink() => "present".into(),
            "absent" | "dir" => "missing".into(),
            _ => "unknown".into(),
        })
    }
    pub fn observed(&self, trace: &Path) -> Result<Map> {
        let mut keys = BTreeSet::new();
        let file = fs::File::open(trace).map_err(io)?;
        let mut calls = TraceCalls::default();
        for line in BufReader::new(file).lines() {
            let Some(line) = calls.complete(line.map_err(io)?)? else {
                continue;
            };
            let Some((call, path, ret)) = syscall(&line) else {
                if line.contains('"') && file_call(&line).is_some() {
                    return Err("Invalid .NET trace path or directory descriptor".into());
                }
                continue;
            };
            // An empty path (e.g. AT_EMPTY_PATH) does not name the output root.
            if path.as_os_str().is_empty() {
                continue;
            }
            calls.observed = true;
            let failed = ret.starts_with("-1");
            let missing = failed && (ret.contains("ENOENT") || ret.contains("ENOTDIR"));
            let path = if path.is_absolute() {
                normalize(&path)
            } else {
                let candidate = normalize(&self.output.join(&path));
                // A miss does not tell us which working directory was used.
                if missing && candidate.starts_with(self.output) {
                    keys.insert(format!("out-absent:{}", relative(&candidate, self.output)?));
                }
                if !missing && candidate.exists() {
                    candidate
                } else {
                    normalize(&self.root.join(&path))
                }
            };
            // A worker can exit mid-call. Keep a possible read or absence
            // when strace reports the path but no return code.
            let interrupted = ret.starts_with('?');
            if path.starts_with(self.output) {
                let rel = relative(&path, self.output)?;
                if missing {
                    keys.insert(format!("out-absent:{rel}"));
                } else if !failed
                    && (self.content.contains_key(&rel) || (interrupted && !rel.is_empty()))
                {
                    keys.insert(format!("out:{rel}"));
                }
                continue;
            }
            if !path.starts_with(self.root) {
                continue;
            }
            let rel = relative(&path, self.root)?;
            if rel == ".git"
                || rel.starts_with(".git/")
                || rel.split('/').any(|part| matches!(part, "bin" | "obj"))
            {
                continue;
            }
            let opened = matches!(call, "open" | "openat" | "openat2" | "creat");
            let kind = if failed {
                if missing {
                    "absent"
                } else if self.tracked.contains(&rel)
                    && (ret.contains("EACCES")
                        || matches!(call, "readlink" | "readlinkat") && ret.contains("EINVAL"))
                {
                    // LinkTarget == null on a regular file is a real observation.
                    "stat"
                } else {
                    continue;
                }
            } else if opened && self.tracked.contains(&rel) {
                "repo"
            } else if opened && self.dirs.contains_key(&rel) {
                "dir"
            } else if self.tracked.contains(&rel) || self.dirs.contains_key(&rel) {
                "stat"
            } else if interrupted {
                "absent"
            } else {
                continue;
            };
            keys.insert(format!("{kind}:{rel}"));
        }
        calls.finish()?;
        let mut found = Map::new();
        for k in &keys {
            if let Some(p) = k.strip_prefix("stat:") {
                if keys.contains(&format!("repo:{p}")) || keys.contains(&format!("dir:{p}")) {
                    continue;
                }
            }
            let value = if k.starts_with("absent:") || k.starts_with("out-absent:") {
                "missing".into()
            } else {
                self.digest(k)?
            };
            found.insert(k.clone(), value);
        }
        Ok(found)
    }
}

// The path may not exist, so it cannot be canonicalized.
fn normalize(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for c in path.components() {
        if c == Component::ParentDir {
            clean.pop();
        } else if c != Component::CurDir {
            clean.push(c.as_os_str());
        }
    }
    clean
}

/// strace -f can print the arguments and return value on different lines.
/// Pair by thread and syscall, even when several threads resume out of order.
#[derive(Default)]
struct TraceCalls {
    pending: BTreeMap<u64, String>,
    observed: bool,
}

impl TraceCalls {
    fn complete(&mut self, line: String) -> Result<Option<String>> {
        if !line.ends_with("<unfinished ...>") && !line.contains("resumed>") {
            return Ok(Some(line));
        }
        let (pid, body) = line
            .split_once(char::is_whitespace)
            .ok_or("Invalid .NET trace thread")?;
        let pid = pid.parse::<u64>().map_err(io)?;
        if let Some(start) = line.strip_suffix("<unfinished ...>") {
            if self.pending.insert(pid, start.to_owned()).is_some() {
                return Err("Overlapping .NET trace calls on the same thread".into());
            }
            return Ok(None);
        }
        if let Some(resume) = body.trim_start().strip_prefix("<... ") {
            let error = "Unmatched .NET trace resumption";
            let (name, tail) = resume.split_once(" resumed>").ok_or(error)?;
            let mut start = self.pending.remove(&pid).ok_or(error)?;
            let (_, call) = start.split_once(char::is_whitespace).ok_or(error)?;
            if call.trim_start().split_once('(').map(|s| s.0) != Some(name) {
                return Err(error.into());
            }
            start.push_str(tail);
            if syscall(&start).is_none() {
                return Err("Incomplete resumed .NET trace call".into());
            }
            return Ok(Some(start));
        }
        Ok(Some(line))
    }

    fn finish(self) -> Result<()> {
        if !self.pending.is_empty() || !self.observed {
            return Err("Incomplete or empty .NET trace".into());
        }
        Ok(())
    }
}

// Native recording requests strace -xx for both the directory and pathname.
fn decode_path(hex: &str) -> Option<PathBuf> {
    let mut path = Vec::new();
    for part in hex.as_bytes().chunks(4) {
        if part.len() != 4 || &part[..2] != b"\\x" {
            return None;
        }
        path.push(u8::from_str_radix(std::str::from_utf8(&part[2..]).ok()?, 16).ok()?);
    }
    Some(PathBuf::from(crate::merge_tree::os(&path).ok()?))
}

fn file_call(line: &str) -> Option<(&str, &str)> {
    let (pid, body) = line.split_once(char::is_whitespace)?;
    pid.parse::<u64>().ok()?;
    let (call, args) = body.trim_start().split_once('(')?;
    super::runner::CALLS
        .split(',')
        .any(|s| s == call)
        .then_some((call, args))
}

fn syscall(line: &str) -> Option<(&str, PathBuf, &str)> {
    let (call, args) = file_call(line)?;
    let (args, ret) = args.rsplit_once(") ")?;
    let ret = ret.trim_start().strip_prefix('=')?.trim_start();
    if ret != "?"
        && !ret.starts_with("? ")
        && !ret.starts_with(|c: char| c == '-' || c.is_ascii_digit())
    {
        return None;
    }
    let (fd, rest) = args.split_once('"')?;
    let mut path = decode_path(rest.split_once('"')?.0)?;
    if !fd.is_empty() {
        let fd = fd.strip_suffix(", ")?;
        let (id, directory) = match fd.split_once('<') {
            Some((id, encoded)) => (id, Some(encoded.strip_suffix('>')?)),
            None => (fd, None),
        };
        if id != "AT_FDCWD" {
            id.parse::<i32>().ok()?;
        }
        // Absolute names ignore the descriptor. An empty name is AT_EMPTY_PATH.
        if !path.as_os_str().is_empty() && !path.has_root() {
            // An undecoded AT_FDCWD is just as ambiguous as a bare descriptor.
            let base = decode_path(directory?)?;
            if !base.has_root() {
                return None;
            }
            path = base.join(path);
        }
    }
    Some((call, path, ret))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_relative_name_uses_the_directory_from_that_call() {
        for fd in ["AT_FDCWD", "23"] {
            let line =
                format!(r#"1 openat({fd}<\x2f\x64>, "\x61", O_RDONLY) = 4<\x2f\x64\x2f\x61>"#);
            assert_eq!(syscall(&line).unwrap().1, Path::new("/d/a"));
        }
        for fd in ["AT_FDCWD", "23", "23<>", r"23<\x64>", r"23<\x2f"] {
            let line = format!(r#"1 openat({fd}, "\x61", O_RDONLY) = 4"#);
            assert!(syscall(&line).is_none());
        }
    }

    #[test]
    fn split_reads_keep_their_own_path_and_result() {
        let mut calls = TraceCalls::default();
        let lines = [
            r#"15 openat(AT_FDCWD<\x2f>, "\x61", O_RDONLY <unfinished ...>"#,
            r#"13 openat(AT_FDCWD<\x2f>, "\x62", O_RDONLY <unfinished ...>"#,
            r#"11 access("\x63", F_OK) = 0"#,
            "13 <... openat resumed>) = -1 ENOENT (No such file or directory)",
            "15 <... openat resumed>) = 7",
        ];
        let mut result = Vec::new();
        for line in lines {
            if let Some(s) = calls.complete(line.into()).unwrap() {
                let (_, path, ret) = syscall(&s).unwrap();
                calls.observed = true;
                result.push((path, ret.starts_with("-1")));
            }
        }
        calls.finish().unwrap();
        assert_eq!(
            result,
            vec![
                ("c".into(), false),
                ("/b".into(), true),
                ("/a".into(), false)
            ]
        );
    }

    #[test]
    fn interrupted_reads_keep_the_path() {
        let mut calls = TraceCalls::default();
        let start = r#"15 openat(AT_FDCWD<\x2f>, "\x61", O_RDONLY <unfinished ...>"#;
        assert!(calls.complete(start.into()).unwrap().is_none());
        let end = calls
            .complete("15 <... openat resumed>) = ?".into())
            .unwrap()
            .unwrap();
        assert_eq!(syscall(&end), Some(("openat", PathBuf::from("/a"), "?")));
    }

    #[test]
    fn incomplete_traces_cannot_certify_a_class() {
        let start = r#"15 openat(AT_FDCWD<\x2f>, "\x61", O_RDONLY <unfinished ...>"#;
        assert!(TraceCalls::default().finish().is_err());
        for invalid in [
            start,
            "13 <... openat resumed>) = 3",
            "15 <... stat resumed>) = 3",
            "15 <... openat resumed>) = ",
        ] {
            let mut calls = TraceCalls::default();
            calls.complete(start.into()).unwrap();
            assert!(calls.complete(invalid.into()).is_err());
        }
        let mut calls = TraceCalls {
            observed: true,
            ..Default::default()
        };
        calls.complete(start.into()).unwrap();
        assert!(calls.finish().is_err());
    }
}
