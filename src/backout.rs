//! Take a landed change back out of a branch when the tests that ran after it landed fail.
use crate::args::Args;
use crate::git::Repo;
use crate::github::Client;
use crate::json::{self, object, Value};
use crate::{files, land, propose, run, snapshot};
use std::path::Path;
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, String>;
const HELP: &str = include_str!("help/backout.txt");
const TRAILER: &str = "Backs-Out: ";

pub fn command(args: &[String]) -> i32 {
    let words = args.iter().take_while(|s| s.as_str() != "--");
    if words.clone().any(|s| matches!(s.as_str(), "-h" | "--help")) {
        print!("{HELP}");
        return 0;
    }
    let done = match args.first().map(String::as_str) {
        Some("find") => find(&args[1..]),
        Some("open") => open(&args[1..]),
        _ => Err("expected find or open".into()),
    };
    done.unwrap_or_else(|e| {
        eprintln!("lit backout: {e}");
        2
    })
}

/// One change that landed: a commit on the branch and the commit before it.
#[derive(Clone, Debug, PartialEq)]
struct Change {
    commit: String,
    before: String,
}

/// What `find` concludes. Everything but `Found` means that no change may be taken back.
#[derive(Debug, PartialEq)]
enum Outcome {
    Found(Change),
    Flaky,
    Older,
    Conflict(Change),
    Remains(Change),
    Backout(Change),
}

fn commit(repo: &Repo, rev: &str) -> Result<String> {
    repo.text(
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ],
        None,
    )
}

fn message(repo: &Repo, commit: &str) -> Result<String> {
    repo.text(&["log", "-1", "--format=%B", commit], None)
}

/// (commit, parents) from `after` to `tip` along first parents, oldest first. An error when the
/// walk does not reach `after`: then the two are not on one line of landings.
fn line(repo: &Repo, after: &str, tip: &str) -> Result<Vec<(String, Vec<String>)>> {
    let rows = repo.text(
        &[
            "rev-list",
            "--first-parent",
            "--parents",
            "--reverse",
            &format!("{after}..{tip}"),
        ],
        None,
    )?;
    let mut expected = after.to_string();
    let mut found = Vec::new();
    for row in rows.lines() {
        let mut fields = row.split_whitespace().map(str::to_string);
        let commit = fields.next().ok_or("Empty commit row")?;
        let parents: Vec<_> = fields.collect();
        if parents.first() != Some(&expected) {
            return Err(format!(
                "{after} is not on the first-parent line of {tip}, so no list of landings leads from one to the other (--tips can say where the branch pointed)"
            ));
        }
        expected = commit.clone();
        found.push((commit, parents));
    }
    if expected != commit(repo, tip)? {
        return Err(format!("{after} is not an ancestor of {tip}"));
    }
    Ok(found)
}

/// Whether `old` is `new` or one of its ancestors.
fn contains(repo: &Repo, new: &str, old: &str) -> Result<bool> {
    let known = repo.output(&["merge-base", "--is-ancestor", old, new], None)?;
    match known.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "Could not check whether {old} is an ancestor of {new}"
        )),
    }
}

/// The changes that landed after `good` up to `bad`, oldest first.
///
/// `tips` are commits that the branch pointed at. A pull request that has merged the branch into
/// itself can land as it is: then the landing before it is a second parent, and only the tips say
/// where one landing ends and the next begins. Without tips the first parents have to.
fn landed(repo: &Repo, good: &str, bad: &str, tips: &[String]) -> Result<Vec<Change>> {
    if tips.is_empty() {
        return on_line(repo, good, bad);
    }
    let tips: std::collections::BTreeSet<_> = tips.iter().map(String::as_str).collect();
    if !tips.contains(good) || !tips.contains(bad) || !contains(repo, bad, good)? {
        return Err("--tips must cover both ends of one history, from good through bad".into());
    }
    let between = repo.text(
        &[
            "rev-list",
            "--parents",
            "--topo-order",
            "--reverse",
            &format!("{good}..{bad}"),
        ],
        None,
    )?;
    let mut changes = Vec::new();
    let mut from = good;
    for row in between.lines() {
        let mut fields = row.split_whitespace();
        let tip = fields.next().ok_or("Empty commit row")?;
        if !tips.contains(tip) {
            continue;
        }
        // A direct landing can have the previous tip as a second parent.
        // An arbitrary ancestor is insufficient: a missing tip would fold
        // another landing into the reversal, even if the tests then passed.
        let parents: Vec<_> = fields.collect();
        if parents.first() != Some(&from) && parents.contains(&from) {
            changes.push(Change {
                commit: tip.into(),
                before: from.into(),
            });
        } else {
            let inner = on_line(repo, from, tip)?;
            if inner.len() > 1 {
                for change in &inner {
                    if pull_request(&message(repo, &change.commit)?).is_none() {
                        return Err(format!(
                            "Cannot separate landings between {from} and {tip} with these --tips"
                        ));
                    }
                }
            }
            changes.extend(inner);
        }
        from = tip;
    }
    Ok(changes)
}

/// The commits that `--tips` names, one a line.
fn tips(args: &Args) -> Result<Vec<String>> {
    let Some(path) = args.optional("--tips") else {
        return Ok(Vec::new());
    };
    let raw = files::read(Path::new(path))?;
    let text = String::from_utf8(raw).map_err(|e| format!("{path}: {e}"))?;
    let tips: Vec<String> = text.split_whitespace().map(str::to_string).collect();
    if tips.is_empty() {
        return Err(format!("{path}: empty --tips file"));
    }
    match tips.iter().find(|t| !snapshot::valid_oid(t)) {
        Some(other) => Err(format!("{path}: {other} is not a full commit ID")),
        None => Ok(tips),
    }
}

/// The changes along first parents. GitHub's merge of a batch adds nothing to the batch's own
/// tree, so the pull requests in it count one by one.
fn on_line(repo: &Repo, good: &str, bad: &str) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    for (commit, parents) in line(repo, good, bad)? {
        let before = parents[0].clone();
        if parents.len() == 2 {
            let tree = |c: &str| repo.text(&["rev-parse", &format!("{c}^{{tree}}")], None);
            if tree(&commit)? == tree(&parents[1])? {
                if let Ok(inner) = line(repo, &before, &parents[1]) {
                    let mut batch = !inner.is_empty();
                    for (c, _) in &inner {
                        batch = batch && trailer(&message(repo, c)?, "Pull-Request: ").is_some();
                    }
                    if batch {
                        changes.extend(inner.into_iter().map(|(commit, parents)| Change {
                            commit,
                            before: parents[0].clone(),
                        }));
                        continue;
                    }
                }
            }
        }
        changes.push(Change { commit, before });
    }
    Ok(changes)
}

fn trailer<'a>(message: &'a str, name: &str) -> Option<&'a str> {
    message.lines().rev().find_map(|l| l.strip_prefix(name))
}

/// The pull request a landed commit came from: lit's own trailer, or the way GitHub words it.
fn pull_request(message: &str) -> Option<u64> {
    let digits = |s: &str| -> Option<u64> {
        let n: String = s.chars().take_while(char::is_ascii_digit).collect();
        n.parse().ok().filter(|n| *n > 0)
    };
    if let Some(n) = trailer(message, "Pull-Request: #").and_then(digits) {
        return Some(n);
    }
    let subject = message.lines().next()?;
    if let Some(rest) = subject.strip_prefix("Merge pull request #") {
        return digits(rest);
    }
    let (_, last) = subject.strip_suffix(')')?.rsplit_once("(#")?;
    last.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| digits(last))?
}

/// The tree of `onto` without the change, or None when later changes build on it.
fn without(repo: &Repo, change: &Change, onto: &str) -> Result<Option<String>> {
    let merge = repo.output(
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            &format!("--merge-base={}", change.commit),
            onto,
            &change.before,
        ],
        None,
    )?;
    match merge.status.code() {
        Some(0) => {
            let tree = String::from_utf8(merge.stdout).map_err(|e| e.to_string())?;
            let tree = tree.trim().to_string();
            if tree == repo.text(&["rev-parse", &format!("{onto}^{{tree}}")], None)? {
                return Err(format!(
                    "{onto} no longer has anything of {}",
                    change.commit
                ));
            }
            Ok(Some(tree))
        }
        Some(1) => Ok(None),
        _ => Err(format!(
            "git merge-tree: {}",
            String::from_utf8_lossy(&merge.stderr).trim()
        )),
    }
}

/// The back-out as a commit on `onto`, or None when Git can't reverse the change there.
fn reversal(
    repo: &Repo,
    change: &Change,
    number: Option<u64>,
    onto: &str,
) -> Result<Option<String>> {
    let Some(tree) = without(repo, change, onto)? else {
        return Ok(None);
    };
    let name = number.map_or_else(
        || format!("{:.12}", change.commit),
        |n| format!("pull request #{n}"),
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    let body = format!("Back out {name}\n\n{TRAILER}{}\n", change.commit);
    repo.commit(&tree, onto, onto, &body, now).map(Some)
}

fn is_backout(repo: &Repo, change: &Change) -> Result<bool> {
    // A merged pull request says so in its own commits, a squashed one in the landing's message.
    let own = repo.text(
        &[
            "log",
            "--format=%B",
            &format!("{}..{}", change.before, change.commit),
        ],
        None,
    )?;
    Ok(trailer(&own, TRAILER).is_some())
}

/// Decide with `passes` alone, which tests one commit.
fn search(
    repo: &Repo,
    (good, bad, onto): (&str, &str, &str),
    tips: &[String],
    repeat: u64,
    passes: &mut dyn FnMut(&str) -> Result<bool>,
) -> Result<Outcome> {
    let changes = landed(repo, good, bad, tips)?;
    if changes.is_empty() {
        return Err("Nothing landed between --good and --bad".into());
    }
    for _ in 0..repeat {
        if passes(bad)? {
            return Ok(Outcome::Flaky);
        }
    }
    if !passes(good)? {
        return Ok(Outcome::Older);
    }
    // changes[low - 1] passes (or good does) and changes[high] fails.
    let (mut low, mut high) = (0, changes.len() - 1);
    while low < high {
        let middle = (low + high) / 2;
        if passes(&changes[middle].commit)? {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    let culprit = changes[low].clone();
    if is_backout(repo, &culprit)? {
        return Ok(Outcome::Backout(culprit));
    }
    let number = pull_request(&message(repo, &culprit.commit)?);
    let Some(fixed) = reversal(repo, &culprit, number, onto)? else {
        return Ok(Outcome::Conflict(culprit));
    };
    Ok(if passes(&fixed)? {
        Outcome::Found(culprit)
    } else {
        Outcome::Remains(culprit)
    })
}

/// Give every attempt its own checkout, even when retrying the same commit.
/// Reusing a directory lets generated files change the result of the next test.
/// A shared clone reads Git objects without sharing the caller's index or refs.
fn trial(repo: &Repo, subdir: &Path, rev: &str, test: &str) -> Result<(i32, u64)> {
    let dir = run::private_dir("lit-backout-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    run::checkout(repo, dir.path(), rev)?;
    // The subproject may be absent or a symlink at an older revision.
    // Do not run elsewhere or count a missing directory as a failed test.
    let root = Repo::new(dir.path())?;
    let cwd = root.path().join(subdir);
    if !cwd.is_dir() || Repo::new(&cwd)?.path() != cwd {
        return Err(format!(
            "The requested workdir is missing or redirected at {rev}"
        ));
    }
    eprintln!("lit backout: testing {rev:.12}");
    let began = Instant::now();
    let status = Command::new("sh")
        .args(["-c", test])
        .current_dir(cwd)
        .env("LIT_COMMIT", rev)
        .status()
        .map_err(|e| format!("sh: {e}"))?;
    // A signal or a missing command says nothing about the change.
    let code = status.code().ok_or("The test command was killed")?;
    if matches!(code, 126 | 127) {
        return Err(format!("The test command could not run (exit {code})"));
    }
    Ok((code, began.elapsed().as_secs()))
}

fn find(arguments: &[String]) -> Result<i32> {
    let args = Args::parse(
        arguments,
        &[
            "--good",
            "--bad",
            "--onto",
            "--tips",
            "--test",
            "--workdir",
            "--repeat",
            "--out",
        ],
    )?;
    if let Some(extra) = args.positional.first() {
        return Err(format!("unexpected argument: {extra}"));
    }
    let workdir = Path::new(args.optional("--workdir").unwrap_or("."));
    // These override Git's directory selection even with an explicit -C.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        if std::env::var_os(key).is_some() {
            return Err(format!("Unset {key} before running backout find"));
        }
    }
    let source = Repo::new(workdir)?;
    let up = source.text(&["rev-parse", "--show-cdup"], None)?;
    let repo = Repo::new(&source.path().join(up))?;
    let subdir = source
        .path()
        .strip_prefix(repo.path())
        .map_err(|e| e.to_string())?;
    let good = commit(&repo, args.required("--good")?)?;
    let bad = commit(&repo, args.required("--bad")?)?;
    let onto = match args.optional("--onto") {
        Some(rev) => commit(&repo, rev)?,
        None => bad.clone(),
    };
    let test = args.required("--test")?;
    let repeat = match args.optional("--repeat") {
        Some(n) => n
            .parse()
            .ok()
            .filter(|n| (1..=10).contains(n))
            .ok_or("--repeat takes 1 to 10")?,
        None => 2,
    };
    let changed = repo.text(
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=no",
        ],
        None,
    )?;
    if !changed.is_empty() {
        return Err("The checkout has uncommitted changes".into());
    }
    let mut runs = Vec::new();
    let mut passes = |rev: &str| -> Result<bool> {
        let (code, seconds) = trial(&repo, subdir, rev, test)?;
        let word = if code == 0 { "passed" } else { "failed" };
        eprintln!("lit backout: {rev:.12} {word} in {seconds}s");
        runs.push(object([
            ("commit", rev.into()),
            ("passed", Value::Bool(code == 0)),
            ("seconds", Value::Number(seconds.to_string())),
        ]));
        Ok(code == 0)
    };
    let tips = tips(&args)?;
    let outcome = search(&repo, (&good, &bad, &onto), &tips, repeat, &mut passes)?;
    let (name, change) = match outcome {
        Outcome::Found(c) => ("found", Some(c)),
        Outcome::Flaky => ("flaky", None),
        Outcome::Older => ("older", None),
        Outcome::Conflict(c) => ("conflict", Some(c)),
        Outcome::Remains(c) => ("remains", Some(c)),
        Outcome::Backout(c) => ("backout", Some(c)),
    };
    let mut report = vec![
        ("outcome", Value::from(name)),
        ("good", good.as_str().into()),
        ("bad", bad.as_str().into()),
        ("tests", Value::Array(runs)),
    ];
    if let Some(change) = &change {
        report.push(("culprit", change.commit.as_str().into()));
        report.push(("before", change.before.as_str().into()));
        if let Some(n) = pull_request(&message(&repo, &change.commit)?) {
            report.push(("pull_request", Value::Number(n.to_string())));
        }
    }
    let report = Value::Object(
        report
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    );
    let text = json::pretty(&report);
    if let Some(out) = args.optional("--out") {
        files::replace(Path::new(out), text.as_bytes()).map_err(|e| format!("{out}: {e}"))?;
    }
    println!("{}", text.trim_end());
    Ok(if name == "found" { 0 } else { 3 })
}

/// The merged pull request whose own last commit this is. Only for its name: without an answer the
/// back-out names the commit.
fn landed_as_it_is(client: &Client, repository: &str, branch: &str, commit: &str) -> Option<u64> {
    let answer = client
        .get(&format!("repos/{repository}/commits/{commit}/pulls"))
        .ok()?;
    answer.array().ok()?.iter().find_map(|pr| {
        let at = |side: &str, key: &str| pr.field(side).ok()?.field(key).ok()?.string().ok();
        let merged = pr.field("merged_at").ok()?.string().is_ok();
        (merged && at("head", "sha") == Some(commit) && at("base", "ref") == Some(branch))
            .then(|| pr.field("number").ok()?.number().ok())?
    })
}

/// The branch of the back-out. A name that starts with lit/ is a record of lit's own, which no batch takes along.
fn head(number: Option<u64>, culprit: &str) -> String {
    match number {
        Some(n) => format!("back-out/{n}-{culprit:.12}"),
        None => format!("back-out/{culprit:.12}"),
    }
}

fn open(arguments: &[String]) -> Result<i32> {
    let args = Args::with_options(
        arguments,
        &[
            "--repository",
            "--branch",
            "--repo",
            "--tips",
            "--label",
            "--notes",
        ],
        &["--dry-run"],
        &[],
    )?;
    let [found] = args.positional[..] else {
        return Err("expected the file that find wrote".into());
    };
    let raw = files::read(Path::new(found))?;
    let report = json::parse(std::str::from_utf8(&raw).map_err(|e| e.to_string())?)?;
    if report.field("outcome")?.string()? != "found" {
        return Err("find named no change to take back".into());
    }
    let oid = |key: &str| -> Result<String> {
        let value = report.field(key)?.string()?;
        if !snapshot::valid_oid(value) {
            return Err(format!("{key} is not a full commit ID"));
        }
        Ok(value.into())
    };
    let (good, bad, culprit) = (oid("good")?, oid("bad")?, oid("culprit")?);
    let repository = args.required("--repository")?;
    let branch = args.optional("--branch").unwrap_or("main");
    let repo = Repo::new(Path::new(args.optional("--repo").unwrap_or(".")))?;
    let destination = land::destination(repository)?;
    repo.text(
        &[
            "fetch",
            "--no-tags",
            &destination,
            &format!("refs/heads/{branch}"),
        ],
        None,
    )?;
    let tip = commit(&repo, "FETCH_HEAD")?;
    // The report comes from a job that ran the code under test, so it only picks among landings.
    let tips = tips(&args)?;
    if tips.is_empty() {
        line(&repo, &bad, &tip)?;
    } else if !tips.contains(&bad) || !contains(&repo, &tip, &bad)? {
        return Err(format!(
            "{branch} never pointed at {bad}, or no longer has it"
        ));
    }
    let change = landed(&repo, &good, &bad, &tips)?
        .into_iter()
        .find(|c| c.commit == culprit)
        .ok_or("The change that find named did not land between its two commits")?;
    // Older first-parent reports predate --tips and carry no predecessor.
    // Compare with the independently reconstructed change, never use the
    // report to choose which commits to revert.
    if (!tips.is_empty() || report.get("before").is_some()) && oid("before")? != change.before {
        return Err(
            "The landing boundary changed since find; check the history and run find again".into(),
        );
    }
    if is_backout(&repo, &change)? {
        return Err("The change is itself a back-out".into());
    }
    let client = Client::new();
    let number = match pull_request(&message(&repo, &culprit)?) {
        Some(n) => Some(n),
        None => landed_as_it_is(&client, repository, branch, &culprit),
    };
    let head = head(number, &culprit);
    for pr in propose::prior(&client, repository, branch, &head)? {
        if !pr.field("isCrossRepository")?.boolean()? {
            println!("{}", pr.field("url")?.string()?);
            return Ok(0);
        }
    }
    let Some(fixed) = reversal(&repo, &change, number, &tip)? else {
        return Err(format!(
            "{branch} moved on and now builds on the change; take it back by hand"
        ));
    };
    let what = number.map_or_else(|| format!("`{culprit}`"), |n| format!("#{n}"));
    let title = message(&repo, &fixed)?
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let mut body = format!(
        "This takes {what} back out of `{branch}`. Tests that ran after it landed fail, and lit traced them to it:\n\n\
         - `{bad}` fails, each time it was tested again.\n- `{good}`, the last commit known good, passes.\n\
         - The commit before {what} passes and `{culprit}`, where it landed, fails.\n\
         - Without it the tests pass.\n\nTo land it again, revert this pull request on a new branch and fix it there.\n"
    );
    if let Some(notes) = args.optional("--notes") {
        let raw = files::read(Path::new(notes))?;
        let text = String::from_utf8(raw).map_err(|e| e.to_string())?;
        body.push_str(&format!("\n{}\n", text.trim()));
    }
    if args.has("--dry-run") {
        println!("{title}\n\n{body}\nWould push {fixed} to {head}.");
        return Ok(0);
    }
    let reference = format!("refs/heads/{head}");
    // A run that stopped between the push and the pull request left the branch: replace that one only.
    let remote = repo.text(&["ls-remote", "--heads", &destination, &reference], None)?;
    let old = remote.split_whitespace().next().unwrap_or_default();
    repo.text(
        &[
            "push",
            &format!("--force-with-lease={reference}:{old}"),
            &destination,
            &format!("{fixed}:{reference}"),
        ],
        None,
    )?;
    let url = propose::create(&client, repository, branch, &head, &title, &body, false)?;
    println!("{url}");
    let made = url.rsplit('/').next().unwrap_or_default();
    if let Some(label) = args.optional("--label") {
        client.post(
            &format!("repos/{repository}/issues/{made}/labels"),
            object([("labels", Value::Array(vec![label.into()]))]),
        )?;
    }
    if let Some(n) = number {
        client.post(
            &format!("repos/{repository}/issues/{n}/comments"),
            object([(
                "body",
                format!("Tests that ran after this landed fail, and pass without it, so {url} takes it back out. The details are there.")
                    .as_str()
                    .into(),
            )]),
        )?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lit_takes_its_own_back_out_along() {
        for number in [None, Some(12)] {
            assert!(!crate::intake::reserved(&head(number, &"a".repeat(40))));
        }
    }
}
