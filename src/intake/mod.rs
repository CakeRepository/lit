//! Coordinate reviewed source revisions through the protected GitHub merge queue.
mod audit;
pub(crate) use audit::trusted_green_at;
mod coordinator;
mod direct;
mod guard;
mod ledger;
mod own;
mod split;
use crate::{
    args::{self, Args},
    collect,
    git::Repo,
    github::Client,
    json::{self, object, Value},
};
#[cfg(test)]
pub(crate) use guard::reserved;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    process::Command,
};
type Map = BTreeMap<String, Value>;
type Refs = BTreeMap<String, String>;
type Member = (u64, String);
type Edit = (String, String, String);
type Result<T> = std::result::Result<T, Error>;
const HELP: &str = include_str!("../help/intake.txt");
#[derive(Debug)]
enum Error {
    UncertainPush,
    Hold(String),
    Resolution(u64),
    Operation(String),
    Usage(String),
}
impl From<String> for Error {
    fn from(s: String) -> Self {
        Self::Operation(s)
    }
}
impl From<&str> for Error {
    fn from(s: &str) -> Self {
        s.to_owned().into()
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UncertainPush => f.write_str(
                "Direct push outcome uncertain. Stopping before queue fallback. Re-read the intake on the next pass.",
            ),
            Self::Hold(s) | Self::Operation(s) | Self::Usage(s) => f.write_str(s),
            Self::Resolution(_) => {
                f.write_str("Source merge needs an author resolution or contains extra changes")
            }
        }
    }
}
fn hold(s: impl Into<String>) -> Error {
    Error::Hold(s.into())
}
fn string<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k)?.string().ok()
}
fn with(v: &Value, k: &str, val: Value) -> Result<Value> {
    let mut m = v.object()?.clone();
    m.insert(k.into(), val);
    Ok(Value::Object(m))
}
fn number(v: &Value) -> Result<f64> {
    if let Value::Number(s) = v {
        s.parse().map_err(|_| "Invalid counter".into())
    } else {
        Err("Invalid counter".into())
    }
}
fn now() -> Result<String> {
    Ok(crate::footprint::cache::iso(crate::footprint::cache::now()?))
}
fn date(s: &str) -> Result<jiff::Timestamp> {
    s.parse()
        .map_err(|_| format!("Invalid timestamp: {s}").into())
}
fn seconds(start: &str, end: &str) -> Result<i64> {
    Ok(((date(end)?.as_nanosecond() - date(start)?.as_nanosecond()) / 1_000_000_000) as i64)
}
/// Missing timestamps in an older ledger are missing measurements.
fn log_round(row: &Value, end: Option<&str>, landed: bool) {
    let Some(end) = end else { return };
    let elapsed = |start: &str| seconds(start, end).ok().filter(|n| *n >= 0);
    if let Some(t) = string(row, "started").and_then(elapsed) {
        println!("Round duration: {t}s");
    }
    if landed {
        if let Some(green) = row.get("source_green_at").and_then(|v| v.object().ok()) {
            for (pr, stamp) in green {
                if let Some(t) = stamp.string().ok().and_then(elapsed) {
                    println!("Source #{pr} checks-to-main: {t}s");
                }
            }
        }
    }
}
fn members(v: &Value) -> Result<Vec<Member>> {
    v.array()?
        .iter()
        .map(|r| {
            let [n, h] = r.array()? else {
                return Err("Invalid intake member".into());
            };
            let n = n.number()?;
            let h = h.string()?;
            if n == 0 || n >= 1 << 31 || !guard::oid(h) {
                return Err(hold("Invalid pinned source"));
            }
            Ok((n, h.into()))
        })
        .collect()
}
fn rows(m: &[Member]) -> Value {
    Value::Array(
        m.iter()
            .map(|(n, h)| Value::Array(vec![(*n).into(), h.as_str().into()]))
            .collect(),
    )
}
fn span(v: &Value, k: &str) -> Result<Vec<Value>> {
    Ok(v.get(k)
        .map(Value::array)
        .transpose()?
        .unwrap_or_default()
        .to_vec())
}

#[derive(Clone, Copy, PartialEq)]
enum Limit {
    All,
    Fixed(usize),
    Auto,
}
/// Flights stacked behind the one in the air (`--stack-depth`).
#[derive(Clone, Copy, PartialEq)]
enum Stack {
    Off,
    One,
    Auto,
    /// Only logs what one stacked flight would have been.
    Plan,
}
struct Intake<'a> {
    src: guard::Sources<'a>,
    repo: Repo,
    url: String,
    target: String,
    active: String,
    originals: bool,
    limit: Limit,
    /// Seconds a lone ready PR waits for others whose required check is still running; 0 is off.
    boarding: i64,
    stack: Stack,
    /// The flight in the air has a protected group (set by each `advance`).
    group_seen: Cell<bool>,
    /// The PR of the flight in the air (also set by each `advance`).
    flying: Cell<Option<u64>>,
    /// Print the departures-board lines of the log.
    board: bool,
    /// Comment on landed sources and open a returned source's note with a go-around line.
    notes: bool,
    /// Set by a tick: `register` then notes labelled PRs whose required check is still running.
    scout: bool,
    /// Only a tick claims flights on the strength of a label.
    scan: Option<(String, BTreeSet<u64>)>,
    pending: RefCell<Vec<u64>>,
    /// Set when `assemble` kept a lone source back to let `pending` ones board.
    boarding_hold: Cell<bool>,
    /// The other lane's record while this lane advances. A direct landing checks first whether
    /// its batch PR holds a protected merge-queue group: landing would move the branch under that
    /// group and restart its run.
    peer: RefCell<Option<Value>>,
    /// The last remote ref listing, with the GitHub write count and pause count it was read at.
    /// A pass reads the same refs several times; it is read again after any push, GitHub write or
    /// pause, so a decision never rests on a listing older than lit's own last change.
    refs_seen: RefCell<Option<(guard::Generation, Refs)>>,
    direct: Option<String>,
    /// `--direct-drift none`: a direct landing puts on the branch only the exact tree its one PR
    /// passed the direct context with, so nothing that changed on the branch since goes untested.
    exact: bool,
    /// `--freshen`: a tick brings labelled PRs whose required check has not passed yet up to date
    /// with the branch, so that check runs on the tree a direct landing would put there.
    freshen: bool,
    /// Immutable Git manifests for the two most recently read (base, tip) pairs.
    verified: Vec<(String, String, Vec<Member>)>,
    /// Who is aboard each batch of lit's own queue, by the batch's name, once checked.
    flown: RefCell<BTreeMap<String, Vec<Member>>>,
    /// The workflows of the commits lit has looked at, by the tree that holds them.
    flows: RefCell<BTreeMap<String, std::rc::Rc<own::Flows>>>,
    here: guard::Here,
    /// This pass has stored lit's own queue once, so that is possible.
    saved: Cell<bool>,
    preview: Option<(String, String, bool)>,
    last_wait: Option<(u64, String, i64)>,
}
/// The options of lit's own queue; None for batches that go through GitHub's.
fn own_queue(a: &Args, action: &str) -> std::result::Result<Option<own::Own>, String> {
    match a.optional("--queue") {
        None | Some("github") => {
            let only = [
                "--land",
                "--dispatch",
                "--after",
                "--pr-check",
                "--no-early-boarding",
            ];
            return match only.iter().find(|o| a.has(o)) {
                Some(option) => Err(format!("argument {option}: needs --queue lit")),
                None => Ok(None),
            };
        }
        Some("lit") => {}
        Some(_) => return Err("argument --queue: expected github or lit".into()),
    }
    if action != "tick" {
        return Err(format!(
            "argument --queue: {action} has nothing to do in lit's own queue, which tick runs"
        ));
    }
    let never = [
        ("--early-boarding", "it does so by itself"),
        ("--freshen", "a batch is tested on the branch as it is"),
        ("--original-prs-only", "it never waits for GitHub's queue"),
        (
            "--boarding-window",
            "pull requests board while their own checks run",
        ),
        ("--direct-drift", "it lands only the exact tree that passed"),
    ];
    if let Some((option, why)) = never.iter().find(|(o, _)| a.has(o)) {
        return Err(format!(
            "argument {option}: --queue lit does not need it, {why}"
        ));
    }
    let workflow = |name: &str| {
        let file = name.rsplit('/').next().unwrap_or(name).to_owned();
        if file.ends_with(".yml") || file.ends_with(".yaml") {
            Ok(file)
        } else {
            Err(format!(
                "expected the file name of a workflow, such as lit.yml, not {name}"
            ))
        }
    };
    Ok(Some(own::Own {
        land: match a.optional("--land") {
            None | Some("push") => own::Land::Push,
            Some("merge") => own::Land::Merge,
            Some("squash") => own::Land::Squash,
            Some(_) => return Err("argument --land: expected push, merge or squash".into()),
        },
        dispatch: a
            .optional("--dispatch")
            .map(workflow)
            .transpose()
            .map_err(|e| format!("argument --dispatch: {e}"))?,
        early: !a.has("--no-early-boarding"),
        behind: match a.optional("--stack-depth") {
            None | Some("auto") => None,
            Some("0") => Some(0),
            Some("1") => Some(1),
            Some("2") => Some(2),
            Some(_) => return Err("argument --stack-depth: expected auto, 0, 1 or 2".into()),
        },
        after: a
            .all("--after")
            .iter()
            .map(|w| workflow(w))
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| format!("argument --after: {e}"))?,
        pull_checks: a.all("--pr-check").iter().map(|&c| c.into()).collect(),
    }))
}
fn execute(argv: &[String], default_cache: &mut Option<PathBuf>) -> Result<()> {
    let err = |s: String| Error::Usage(args::error("intake", HELP, s));
    let a = Args::with_options(
        argv,
        &[
            "--context",
            "--direct-context",
            "--direct-drift",
            "--branch",
            "--max-batch",
            "--boarding-window",
            "--stack-depth",
            "--repo-dir",
            "--label",
            "--since",
            "--queue",
            "--land",
            "--dispatch",
            "--after",
            "--pr-check",
        ],
        &[
            "--original-prs-only",
            "--no-wait",
            "--no-flight-board",
            "--flight-notes",
            "--freshen",
            "--early-boarding",
            "--no-early-boarding",
        ],
        &[],
    )
    .map_err(err)?;
    let repository = *a
        .positional
        .first()
        .ok_or_else(|| err("the following arguments are required: repository".into()))?;
    a.required("--context").map_err(err)?;
    let mut checks = vec![guard::Check::new(a.all("--context"))];
    if a.has("--direct-context") {
        checks.push(guard::Check::new(a.all("--direct-context")));
    }
    collect::repository_parts(repository).map_err(|_| hold("Invalid GitHub repository"))?;
    let branch = a.optional("--branch").unwrap_or("main");
    let action = *a
        .positional
        .get(1)
        .ok_or_else(|| err("the following arguments are required: action".into()))?;
    let rest = &a.positional[2..];
    let limit = match a.optional("--max-batch") {
        None => Limit::All,
        Some("auto") => Limit::Auto,
        Some(s) => Limit::Fixed(
            s.parse::<usize>()
                .ok()
                .filter(|&n| n > 0 && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| {
                    err("argument --max-batch: expected auto or a positive whole number".into())
                })?,
        ),
    };
    let boarding = match a.optional("--boarding-window") {
        None => 0,
        Some(s) => {
            s.parse::<i64>()
                .ok()
                .filter(|&n| {
                    (0..=1440).contains(&n)
                        && (s == "0" || !s.starts_with('0'))
                        && s.bytes().all(|b| b.is_ascii_digit())
                })
                .ok_or_else(|| {
                    err(
                        "argument --boarding-window: expected a whole number of minutes, 0 to 1440"
                            .into(),
                    )
                })?
                * 60
        }
    };
    let own = own_queue(&a, action).map_err(err)?;
    for option in ["--context", "--direct-context"] {
        let any = |c: &&&str| c.starts_with("check:");
        if let (None, Some(check)) = (&own, a.all(option).iter().find(any)) {
            return Err(err(format!("argument {option}: {check} needs --queue lit")));
        }
    }
    let stack = match a.optional("--stack-depth") {
        _ if own.is_some() => Stack::Off,
        None | Some("0") => Stack::Off,
        Some("1") => Stack::One,
        Some("auto") => Stack::Auto,
        Some("plan") => Stack::Plan,
        Some(_) => return Err(err(
            "argument --stack-depth: expected auto, plan, 0 or 1; deeper stacks are not supported yet"
                .into(),
        )),
    };
    let exact = match a.optional("--direct-drift") {
        None | Some("files") => false,
        Some("none") => true,
        Some(_) => return Err(err("argument --direct-drift: expected files or none".into())),
    };
    if !matches!(action, "ready" | "drain" | "tick" | "withdraw" | "report") {
        return Err(err(format!("invalid intake action: {action}")));
    }
    if (a.has("--label") && action != "tick")
        || (a.has("--since") && action != "report")
        || (a.has("--freshen") && action != "tick")
        || (a.has("--no-wait") && action != "drain")
    {
        return Err(err("unrecognized action option".into()));
    }
    let correct = match action {
        "ready" => !rest.is_empty(),
        "withdraw" => rest.len() == 2,
        "report" => rest.len() == 1,
        _ => rest.is_empty(),
    };
    if !correct {
        return Err(err(format!("wrong number of arguments for {action}")));
    }
    let number = |s: &str| {
        s.parse::<u64>()
            .ok()
            .filter(|&n| n > 0 && n < 1 << 31)
            .ok_or_else(|| hold("Invalid source PR number"))
    };
    let target = format!("refs/heads/{branch}");
    let active = format!("refs/heads/lit/active/{branch}");
    // Check before using the branch in the default cache path.
    let checked = Command::new("git")
        .args(["check-ref-format", &active])
        .status()
        .map_err(|e| e.to_string())?;
    if !checked.success() {
        return Err(hold("Invalid intake branch"));
    }
    let dir = match a.optional("--repo-dir") {
        Some(s) => PathBuf::from(s),
        None => std::env::home_dir()
            .ok_or("Home directory not available")?
            .join(".cache/lit")
            .join(repository)
            .join(format!("{branch}.git")),
    };
    if !a.has("--repo-dir") {
        *default_cache = Some(dir.clone());
    }
    if !dir.exists() {
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let s = Command::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(&dir)
            .status()
            .map_err(|e| e.to_string())?;
        if !s.success() {
            return Err("Could not initialize bare repository".into());
        }
    }
    let repo = Repo::new(&dir)?;
    if repo.text(&["rev-parse", "--is-bare-repository"], None)? != "true" {
        return Err(Error::Usage(
            "--repo-dir must be a dedicated bare repository".into(),
        ));
    }
    let client = Client::new();
    let mut intake = Intake {
        src: guard::Sources {
            repository,
            branch,
            context: &checks[0].label,
            checks: &checks,
            early: action == "tick" && a.has("--early-boarding"),
            unsettled: Default::default(),
            client: &client,
            seen: Default::default(),
        },
        repo,
        url: format!("https://github.com/{repository}.git"),
        target,
        active,
        originals: a.has("--original-prs-only"),
        limit,
        boarding,
        stack,
        group_seen: Cell::new(false),
        flying: Cell::new(None),
        board: !a.has("--no-flight-board"),
        notes: a.has("--flight-notes"),
        scout: false,
        scan: None,
        pending: RefCell::new(Vec::new()),
        boarding_hold: Cell::new(false),
        peer: RefCell::new(None),
        refs_seen: RefCell::new(None),
        direct: checks.get(1).map(|c| c.label.clone()),
        exact,
        freshen: a.has("--freshen"),
        verified: Vec::new(),
        flown: Default::default(),
        flows: Default::default(),
        here: guard::Here::default(),
        saved: Cell::new(false),
        preview: None,
        last_wait: None,
    };
    match action {
        "withdraw" => {
            let n = number(rest[0])?;
            if !guard::oid(rest[1]) {
                return Err(Error::Usage(
                    "withdraw requires the exact 40-hex source head".into(),
                ));
            }
            intake.push(vec![(guard::pin(n), rest[1].into(), String::new())])
        }
        "report" => intake.report(number(rest[0])?, a.optional("--since")),
        "tick" => {
            let label = a.optional("--label").unwrap_or("lit-ready");
            match &own {
                Some(own) => intake.own_tick(label, own),
                None => intake.tick(label),
            }
        }
        "ready" => {
            intake.register(&rest.iter().map(|s| number(s)).collect::<Result<Vec<_>>>()?)?;
            intake.drain(true)
        }
        _ => intake.drain(!a.has("--no-wait")),
    }
}
pub fn command(argv: &[String]) -> i32 {
    if argv
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        print!("{HELP}");
        return 0;
    }
    let session = crate::handback::begin();
    let mut default_cache = None;
    let result = execute(argv, &mut default_cache);
    if let Some(cache) = default_cache {
        if let Err(e) = session.finish(&[cache]) {
            eprintln!("lit: could not give the intake cache back to its folder's owner: {e}");
        }
    }
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            if matches!(e, Error::Usage(_)) {
                2
            } else {
                1
            }
        }
    }
}

fn repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::String(s) => {
            let quote = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(quote);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c)
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        Value::Array(v) => format!("[{}]", v.iter().map(repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => {
            let mut keys = m.keys().collect::<Vec<_>>();
            keys.sort_by_key(|k| {
                ["number", "author", "requires", "conflicts"]
                    .iter()
                    .position(|s| s == *k)
                    .unwrap_or(5)
            });
            format!(
                "{{{}}}",
                keys.iter()
                    .map(|k| format!("{}: {}", repr(&Value::String((**k).clone())), repr(&m[*k])))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        v => json::canonical(v),
    }
}
