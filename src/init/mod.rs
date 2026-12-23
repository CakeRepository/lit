//! `lit init`: writes the workflow that gives a repository lit's own merge queue. It reads what the
//! repository already has, its workflows and the rules of its branch, and changes nothing where lit
//! could not land anything, or would land what the tests never saw together: then it says what is in
//! the way.
use crate::workflow::{
    expression::{of_the_run, own_group, Event},
    goes_by, in_general, literally, local, stands_for, About, Workflow, PLACE,
};
use crate::{args::Args, collect, files, github::Client, json::Value, propose::encode};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const HELP: &str = include_str!("../help/init.txt");
/// The App id of GitHub Actions itself.
const ACTIONS: u64 = 15368;
/// The workflow lit writes.
const FILE: &str = "lit.yml";
/// Where lit itself is published.
const HOME: &str = "CakeRepository/lit";
/// The step that runs lit, up to the commit it is pinned to.
const STEP: &str = "uses: CakeRepository/lit/actions/batcher@";
/// The last release without a queue of its own.
const WITHOUT: [u64; 3] = [0, 1, 28];
/// How a workflow asks what it runs for. A batch has no pull request.
const PULL: [&str; 23] = [
    "github.event_name",
    "github.event.",
    "github.head_ref",
    "github.base_ref",
    "GITHUB_EVENT_",
    "GITHUB_HEAD_REF",
    "GITHUB_BASE_REF",
    "refs/pull/",
    "refs/heads/'",
    "refs/heads/*",
    "github.ref !=",
    "github.ref_name !=",
    "ref_type",
    "GITHUB_REF_TYPE",
    "context.issue",
    "context.payload",
    "context.eventName",
    "semantic-pull-request",
    "actions/labeler",
    "autofix-ci/action",
    "dependency-review-action",
    "size-limit-action",
    "compressed-size-action",
];
/// And what is another after a landing, which lit's token pushed, than after any other push.
const PUSH: [&str; 3] = ["github.event_name", "github.event.", "GITHUB_EVENT_"];
/// How it asks who started it. For lit that is `github-actions[bot]`.
const ACTOR: [&str; 3] = ["github.actor", "github.triggering_actor", "GITHUB_ACTOR"];
/// The signs that it asks for that, and does not only sign in with it.
const ASKED: [&str; 4] = ["==", "!=", "[bot]", "contains("];
/// How a workflow finds out what changed.
const CHANGES: [&str; 5] = [
    "changed-files",
    "HEAD^",
    "HEAD~",
    "affected",
    "fetch-depth: 2",
];

enum Stop {
    Usage(String),
    /// lit cannot work here before something changes.
    Cannot(String),
}
impl From<String> for Stop {
    fn from(why: String) -> Self {
        Self::Cannot(why)
    }
}
impl From<&str> for Stop {
    fn from(why: &str) -> Self {
        Self::Cannot(why.into())
    }
}
type Result<T> = std::result::Result<T, Stop>;

pub fn command(argv: &[String]) -> i32 {
    let mut options = argv.iter().take_while(|a| a.as_str() != "--");
    if options.any(|a| matches!(a.as_str(), "-h" | "--help")) {
        print!("{HELP}");
        return 0;
    }
    match init(argv) {
        Ok(said) => {
            print!("{said}");
            0
        }
        Err(Stop::Usage(why)) => {
            eprintln!("{why}");
            2
        }
        Err(Stop::Cannot(why)) => {
            eprintln!("{}", why.trim_end());
            1
        }
    }
}

/// How GitHub merges here.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Merge,
    Squash,
    Push,
}
impl Way {
    fn name(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Push => "push",
        }
    }
}
/// A published release of lit.
struct Release {
    tag: String,
    commit: String,
    /// The SHA-256 of its list of checksums.
    checksums: String,
}
/// Everything the workflow depends on.
struct Plan {
    /// The options it was made with, to be given again.
    options: String,
    branch: String,
    label: String,
    private: bool,
    /// Someone has to approve a pull request.
    reviews: bool,
    /// What a pull request and a batch have to pass.
    tests: Vec<Workflow>,
    /// The checks that are about a pull request itself.
    about: Vec<String>,
    /// The names of the other workflows that report one of those.
    also: Vec<String>,
    /// The required checks that no workflow here reports.
    outside: Vec<String>,
    /// What a push to the branch starts, which a landing by the workflow's own token does not.
    after: Vec<Workflow>,
    /// The names that checks have here already.
    taken: BTreeSet<String>,
    /// Whether a job that names no permissions may write.
    writes: bool,
    land: Way,
    release: Release,
    /// The default branch, where that is another.
    home: Option<String>,
}

fn init(argv: &[String]) -> Result<String> {
    let usage = |why: String| {
        let how = HELP.split("\n\n").next().unwrap_or_default();
        Stop::Usage(format!("{how}\nlit init: error: {why}"))
    };
    let options = [
        "--repository",
        "--branch",
        "--test",
        "--pr-check",
        "--after",
        "--land",
        "--label",
    ];
    let a = Args::with_options(argv, &options, &["--dry-run", "--update"], &[]).map_err(usage)?;
    if let Some(extra) = a.positional.first() {
        return Err(usage(format!("unrecognized argument: {extra}")));
    }
    let root = PathBuf::from(
        git(Path::new("."), &["rev-parse", "--show-toplevel"]).map_err(|_| {
            "Run lit init inside a checkout of the repository: it writes a workflow file there."
        })?,
    );
    let repository = match a.optional("--repository") {
        Some(name) => name.to_owned(),
        None => git(&root, &["remote", "get-url", "origin"])
            .ok()
            .and_then(|url| repository(&url))
            .ok_or("Could not tell which GitHub repository this is: there is no remote `origin` on GitHub. Name it with --repository OWNER/NAME.")?,
    };
    collect::repository_parts(&repository).map_err(usage)?;
    let label = a.optional("--label").unwrap_or("lit-ready").to_owned();
    let place = root.join(PLACE);
    let client = Client::new();
    let dry = a.has("--dry-run");
    if a.has("--update") {
        return update(&place.join(FILE), &release(&client)?, dry);
    }
    let there = place.join(FILE).exists();
    if there && !dry {
        return Err(format!("lit is set up here already: {PLACE}/{FILE} exists. `lit init --update` moves it to this version of lit, and `lit init --dry-run` says whether something is in its way. Delete the file first to have all of it written again.").into());
    }

    let about = client.get(&format!("repos/{repository}")).map_err(|e| {
        format!("Could not read {repository}: {e}. A private repository needs a token: sign in with `gh auth login`, or set GH_TOKEN.")
    })?;
    if about.get("fork").is_some_and(Value::truthy) && a.optional("--repository").is_none() {
        let parent = about.get("parent").and_then(|p| text(p, "full_name"));
        let (of, name) = match parent {
            Some(parent) => (format!(" of {parent}"), parent),
            None => (String::new(), "OWNER/NAME"),
        };
        return Err(format!("The remote `origin` is {repository}, a fork{of}. Say in which of the two lit is to land pull requests: --repository {name}, or --repository {repository} for the fork itself.").into());
    }
    let branch = match a
        .optional("--branch")
        .or_else(|| text(&about, "default_branch"))
    {
        Some(branch) => branch.to_owned(),
        None => return Err("GitHub names no default branch. Name one with --branch.".into()),
    };
    let rules = rules(&client, &repository, &branch)?;
    let log = format!("origin/{branch}");
    let log = [
        "log",
        "--first-parent",
        "-n",
        "40",
        "--format=%P%x09%s",
        &log,
    ];
    let ways = rules.ways(&about);
    let land = match a.optional("--land") {
        None => way(&ways, &git(&root, &log).unwrap_or_default()).ok_or("This repository allows neither merge commits nor squash merging, and lit lands with one of the two. Allow squash merging: Settings, General, Pull Requests.")?,
        Some("merge") => Way::Merge,
        Some("squash") => Way::Squash,
        Some("push") => Way::Push,
        Some(_) => return Err(usage("argument --land: expected squash, merge or push".into())),
    };
    let mut blocked = rules.block(&branch, land, &ways);
    // GitHub sends whoever asks for a branch by its old name on to the new one.
    let named_lit = client.get(&format!("repos/{repository}/branches/lit"));
    if named_lit.is_ok_and(|b| text(&b, "name") == Some("lit")) {
        blocked.push("This repository has a branch called `lit`. Next to it Git cannot have `lit/...`, where lit keeps its records. Rename or delete that branch.".into());
    }
    let mut all = workflows(&place)?;
    for w in &mut all {
        w.follow(&|path| used(&root, path), &[]);
        w.know(&branch);
        // Whoever has a batch pass it says that it tests something.
        let test = a.all("--test").iter().any(|name| file_of(name) == w.file);
        if test && w.about() == About::Pull {
            w.trust();
        }
    }
    let runs_lit = |w: &Workflow| !w.naming(&[STEP]).is_empty();
    let (mut runs_lit, all): (Vec<_>, Vec<_>) = all.into_iter().partition(runs_lit);
    runs_lit.retain(|w| w.file != FILE);
    let given = |but: &str| -> String {
        let words = argv.iter().filter(|word| *word != but);
        words.map(|word| format!(" {}", typed(word))).collect()
    };
    let chosen = Chosen {
        tests: a.all("--test"),
        about: a.all("--pr-check"),
        given: given(""),
    };
    let mut sorted = match sort(&all, &chosen, &rules.required, &branch) {
        Err(why) if blocked.is_empty() => return Err(why),
        Err(_) => return Err(in_the_way(&branch, &blocked)),
        Ok(sorted) => sorted,
    };
    let mut notes = Vec::new();
    let home = text(&about, "default_branch").filter(|home| *home != branch);
    let home = home.map(str::to_owned);
    // What a batch runs: the tests, and for each of them the workflows here that it calls.
    let mut parts = sorted.tests.clone();
    for w in &sorted.tests {
        parts.extend(w.calls(w.batch()).into_iter().skip(1).cloned());
    }
    let (mut changed, shared) = apart(&mut parts, &mut notes);
    blocked.append(&mut sorted.blocked);
    blocked.extend(shared);
    blocked.extend(clashes(&sorted.tests, &branch, &mut notes));
    if !blocked.is_empty() {
        return Err(in_the_way(&branch, &once(blocked)));
    }
    notes.append(&mut sorted.notes);
    let head = git(&root, &["symbolic-ref", "-q", "HEAD"]);
    let own = "refs/heads/lit";
    if head.is_ok_and(|h| h == own) || git(&root, &["rev-parse", "--verify", "-q", own]).is_ok() {
        notes.push("There is a branch called `lit` here. Give it another name before you push it: next to one of that name GitHub cannot have `lit/...`, where lit keeps its records.".into());
    }
    let Sorted { tests, left, .. } = &sorted;
    if !runs_lit.is_empty() {
        notes.push(format!("{} {} lit already. Delete {} in the same commit, unless another branch is what that looks after: two queues for one branch throw each other's batches away.", names(&runs_lit), if runs_lit.len() == 1 { "runs" } else { "run" }, if runs_lit.len() == 1 { "it" } else { "them" }));
    }
    if rules.unseen {
        notes.push(format!("Only an administrator can see all of the protection of {branch}. Let one run `lit init{} --dry-run`, which says whether something there is in lit's way.", given("--dry-run")));
    }
    if !sorted.twins.is_empty() {
        notes.push(format!("{} goes by the name of another test, and lit tells workflows apart by their names. So a batch has to pass all of them. Change its `name:` if it should not.", names(&sorted.twins)));
    }
    let private = about.get("private").is_none_or(Value::truthy);
    let after = after(&all, tests, a.all("--after"), &branch, private, &mut notes)?;
    let reports = |w: &Workflow| sorted.also.contains(&w.name);
    let (stands, left): (Vec<_>, Vec<_>) = left.iter().cloned().partition(reports);
    if !stands.is_empty() {
        let (does, it) = match stands.len() {
            1 => ("reports the check of a test without doing its work", "it"),
            _ => ("report the check of a test without doing its work", "them"),
        };
        notes.push(format!("{} {does}, so a batch goes without {it}. lit waits for {it} on the pull requests that have {it}.", names(&stands)));
    }
    if !left.is_empty() {
        notes.push(format!("{} will not be run for a batch, and lit does not wait for {}. Name every workflow that has to pass with --test to change that.", names(&left), if left.len() == 1 { "it" } else { "them" }));
    }
    let named = |check: &&String| {
        let mut named = chosen.about.iter();
        named.any(|said| said == check || stands_for(said, "", check))
    };
    let checks = sorted.about.iter().filter(|check| !named(check)).cloned();
    let (code, title): (Vec<_>, Vec<_>) = checks.partition(|c| sorted.skipped.contains_key(c));
    if !title.is_empty() {
        notes.push(format!("{} {} about the pull request itself and not the code, so a batch goes without. If that is wrong, take it out of `pr-checks` in {FILE}.", few(&title).0, if title.len() == 1 { "is" } else { "are" }));
    }
    let (some, code): (Vec<_>, Vec<_>) = code.into_iter().partition(|c| sorted.skipped[c]);
    for (checks, lands) in [(code, false), (some, true)] {
        let (runs, them, tests) = match checks.len() {
            0 => continue,
            1 => ("runs", "it", "If it tests the code"),
            _ => ("run", "them", "If one of them tests the code"),
        };
        let runs = match lands {
            true => format!("{runs} for some pull requests and for pushes, and by the `if:` of the job not for a batch, which"),
            false => format!("only {runs} for pull requests, by the `if:` of the job, so a batch"),
        };
        notes.push(format!("{} {runs} goes without {them}. {tests}, let it run where `github.event_name == 'workflow_dispatch'` too, and take it out of `pr-checks` in {FILE}.", few(&checks).0));
    }
    if !sorted.outside.is_empty() {
        let often = if private {
            "every hour"
        } else {
            "every 15 minutes"
        };
        notes.push(format!("{branch} also requires {}, which lit finds in no workflow here. lit waits for it on every pull request, but it does not run for a batch. If one of your workflows reports it, name that one with --test. GitHub may not tell lit when it is there, so lit also looks {often}.", ticked(&sorted.outside)));
    }
    let mut also = sorted.also.clone();
    if !rules.others.is_empty() {
        let others: Vec<_> = rules.others.iter().cloned().collect();
        let (rule, asks) = match others.len() {
            1 => ("the rule", "it asks"),
            _ => ("the rules", "they ask"),
        };
        // One of these may be what it waits for.
        let more = all.iter().filter(|w| {
            let runs = w.runs_for_pulls(&branch) || w.runs_for("pull_request_target", &branch);
            runs && tests.iter().all(|test| test.file != w.file)
        });
        let more: Vec<_> = more.cloned().collect();
        also.extend(more.iter().map(|w| w.name.clone()));
        let hears = match more.len() {
            0 => "sees it when it next looks, an hour later at most".to_owned(),
            n => format!(
                "looks again when {} {}. What comes from elsewhere it sees an hour later at most",
                names(&more),
                if n == 1 { "ends" } else { "end" }
            ),
        };
        notes.push(format!("{branch} also has {rule} {}, which lit init does not know. lit waits for what {asks} of a pull request, and {hears}.", ticked(&others)));
    }
    if rules.talks {
        notes.push(format!("{branch} requires every conversation on a pull request to be resolved, and GitHub starts no workflow for that. lit sees it when it next looks, an hour later at most, or at once if you take the label off and put it on again."));
    }
    // Only administrators can read this.
    let rights = client.get(&format!("repos/{repository}/actions/permissions/workflow"));
    let rights = rights.unwrap_or(Value::Null);
    let rights = text(&rights, "default_workflow_permissions");
    // The tests are the first of the parts.
    for (w, part) in tests.iter().zip(&mut parts) {
        let silent: Vec<_> = w.silent_jobs().iter().map(|j| j.to_string()).collect();
        let lent = w.lends(rights == Some("write"));
        let (few, one) = few(&silent);
        let (names, has, it) = if one {
            ("names", "has", "it")
        } else {
            ("name", "have", "they")
        };
        if silent.is_empty() {
        } else if lent.is_empty() && rights.is_none() {
            notes.push(format!("In {}, {few} {names} no permissions while others do. Only an administrator can see whether such a job may write here, so lit took it that it may not. If it has to, run lit init as one, or add what it needs in {FILE}.", w.file));
        } else if lent.is_empty() {
            // It has there what it has for a pull request.
        } else if rights == Some("read") && !w.has("workflow_call") && part.only_reads() {
            let more = if one {
                "names none itself"
            } else {
                "name none themselves"
            };
            changed.push((w.file.clone(), format!("added `permissions:` at the top, so that {few} may do no more in a batch than for a pull request. {} {more}, and would have there what the others ask for: {}", if one { "It" } else { "They" }, ticked(&lent))));
        } else {
            let own = if one { "it" } else { "them" };
            let how = match rights {
                None => " An administrator who runs lit init has that done: only they can see what such a job may do here.",
                Some(_) => "",
            };
            notes.push(format!("In {0}, {few} {names} no permissions while others do. In a batch {it} {has} what these ask for, {1}, with code that has not landed yet. To keep that from {own}, put `permissions:` with what {it} may have at the top of {0}.{how}", w.file, ticked(&lent)));
        }
    }
    let here = all.iter().flat_map(Workflow::job_names);
    let again = argv.iter().filter(|word| *word != "--dry-run");
    let again: String = again.map(|word| format!(" {}", typed(word))).collect();
    let mut plan = Plan {
        options: again.replace(char::is_control, " "),
        writes: rights == Some("write"),
        taken: here
            .chain(rules.required.iter().map(|(check, _)| check.as_str()))
            .map(str::to_lowercase)
            .collect(),
        also,
        release: release(&client)?,
        reviews: rules.reviews,
        branch,
        label,
        private,
        tests: vec![],
        about: sorted.about,
        outside: sorted.outside,
        after: vec![],
        land,
        home,
    };
    let closing: Vec<_> = all
        .iter()
        .filter(|w| {
            w.has("pull_request") && w.filter("pull_request", "types").contains(&"closed")
                || w.has("pull_request_target")
                    && w.filter("pull_request_target", "types").contains(&"closed")
        })
        .cloned()
        .collect();
    if !closing.is_empty() {
        notes.push(format!("{} starts when a pull request is closed. GitHub does not start it for those lit lands, because lit uses the workflow's own token. If it matters, let a push to {} start it instead and name it with --after.", names(&closing), plan.branch));
    }
    // Only administrators can read this.
    let allowed = client.get(&format!("repos/{repository}/actions/permissions"));
    let allowed = allowed.unwrap_or(Value::Null);
    if allowed.get("enabled").is_some_and(|on| !on.truthy()) {
        notes.push("GitHub Actions is switched off for this repository, and that is where lit runs. Switch it on: Settings, Actions, General.".into());
    }
    if text(&allowed, "allowed_actions").is_some_and(|a| a != "all") {
        notes.push(format!("This repository only runs the actions it names. Add `{HOME}/actions/*` to them: Settings, Actions, General."));
    }
    if about.get("has_pages").is_some_and(Value::truthy) {
        let pages = client.get(&format!("repos/{repository}/pages")).ok();
        let legacy = pages.is_some_and(|p| {
            text(&p, "build_type") == Some("legacy")
                && p.get("source").and_then(|s| text(s, "branch")) == Some(&plan.branch)
        });
        if legacy {
            notes.push(format!("GitHub Pages builds this repository's site from {}. GitHub does not rebuild it for what a workflow's own token lands: build the site with a workflow and name that with --after.", plan.branch));
        }
    }

    // Each file as it will be. One can be on both lists.
    let parts = parts.iter().chain(&after);
    let mut files: BTreeMap<_, _> = parts.rev().map(|w| (w.file.clone(), w.clone())).collect();
    for (list, trigger, why) in [
        (&sorted.tests, "workflow_call", "run it for a batch"),
        (&after, "workflow_dispatch", "start it after a landing"),
    ] {
        for file in list.iter().map(|w| &w.file) {
            let Some(w) = files.get_mut(file).filter(|w| !w.has(trigger)) else {
                continue;
            };
            if w.add_trigger(trigger) {
                let what = format!("added `{trigger}:`, so that lit can {why}");
                changed.push((file.clone(), what));
            } else {
                notes.push(format!("Add `{trigger}:` under `on:` in {file}, so that lit can {why}. lit could not tell where it goes there."));
            }
        }
    }
    let at = |path: &str| {
        let found = used(&root, path)?;
        Some(files.get(&found.file).cloned().unwrap_or(found))
    };
    let made = |list: &[Workflow]| {
        let mut made: Vec<_> = list.iter().map(|w| files[&w.file].clone()).collect();
        made.iter_mut().for_each(|w| w.follow(&at, &[]));
        made
    };
    plan.tests = made(&sorted.tests);
    plan.after = made(&after);
    notes.extend(doubts(&plan.tests, &plan.branch));
    for w in &plan.after {
        notes.extend(landed(w, &plan.branch));
    }
    if let Some(home) = &plan.home {
        let calls = plan.tests.iter().flat_map(|w| w.calls(w.batch()));
        let used: BTreeSet<_> = calls.chain(&plan.after).map(|w| w.file.clone()).collect();
        let used: Vec<_> = used.into_iter().collect();
        notes.insert(0, format!("GitHub reads {FILE} on {home} for what wakes lit up, and on {} for a batch. So it has to be on both, and so do the workflows that it calls and starts, with the triggers they have here: {}.", plan.branch, ticked(&used)));
    }
    let notes = once(notes);
    let text = plan.workflow();
    if !dry {
        for (file, w) in &files {
            if changed.iter().any(|(changed, _)| changed == file) {
                write(&place.join(file), &w.text)?;
            }
        }
        write(&place.join(FILE), &text)?;
    }
    if there {
        let notes = match notes.is_empty() {
            true => String::new(),
            false => format!("\nLook at this:\n{}", bullets(&notes)),
        };
        return Ok(format!("{PLACE}/{FILE} is there already, so nothing was changed. Nothing is in lit's way on {}.\n{notes}\nThis is what lit init would write now.\n\n--- {PLACE}/{FILE}\n{text}---\n", plan.branch));
    }
    Ok(plan.report(&repository, &changed, &notes, dry.then_some(&text)))
}
/// Moves the workflow that is there to `release`, and leaves the rest of it as it is.
fn update(path: &Path, release: &Release, dry: bool) -> Result<String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => {
            return Err(format!("There is no {PLACE}/{FILE} here. lit init writes it.").into())
        }
    };
    let pin = format!("{} # {}", release.commit, release.tag);
    let mut rows = vec![
        (STEP, pin.as_str()),
        ("version: ", &release.tag),
        ("checksums: ", &release.checksums),
    ];
    let mut before = None;
    let mut next = String::new();
    for line in text.split_inclusive('\n') {
        // The first of them is the step, and the other two are among its inputs.
        let step = rows.len() < 3;
        let found = rows.iter().position(|(key, _)| {
            let named = line.trim_start().trim_start_matches("- ").starts_with(key);
            named && (step || *key == STEP)
        });
        let Some(found) = found else {
            next += line;
            continue;
        };
        let (key, value) = rows.remove(found);
        let at = line.find(key).unwrap_or_default() + key.len();
        if key == "version: " {
            before = Some(line[at..].trim().to_owned());
        }
        next += &line[..at];
        next += value;
        next += &line[line.trim_end().len()..];
    }
    let Some(before) = before.filter(|_| rows.is_empty()) else {
        return Err(format!("{PLACE}/{FILE} does not name a release of lit the way lit init writes it, so nothing was changed.").into());
    };
    if next == text {
        return Ok(format!("{PLACE}/{FILE} runs lit {before} already.\n"));
    }
    if !dry {
        write(path, &next)?;
    }
    let how = if dry { "would move" } else { "moved" };
    Ok(format!("{how} {PLACE}/{FILE} from lit {before} to {}. Merge the change by hand, since lit does not land what changes a workflow.\n", release.tag))
}
fn write(path: &Path, text: &str) -> Result<()> {
    files::replace(path, text.as_bytes()).map_err(|e| files::error(path, e).into())
}
fn git(dir: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let done = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("Could not run git: {e}"))?;
    if done.status.success() {
        Ok(String::from_utf8_lossy(&done.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&done.stderr).trim().to_owned())
    }
}
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.string().ok()
}
fn in_the_way(branch: &str, what: &[String]) -> Stop {
    let what = bullets(what);
    format!("lit is not set up for {branch} yet, and nothing was changed here. In the way:\n{what}\nThen run lit init again.").into()
}
fn bullets(lines: &[String]) -> String {
    lines.iter().map(|l| format!("- {l}\n")).collect()
}
/// Each of `all` once, in the same order.
fn once(all: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let all = all.into_iter();
    all.filter(|one| seen.insert(one.clone())).collect()
}
/// The name of a workflow's file as a word that can be part of a job's id.
fn stem(file: &str) -> String {
    let stem = &file[..file.rfind('.').unwrap_or(file.len())];
    let fine = |c: char| c == '_' || c.is_ascii_alphanumeric();
    stem.chars()
        .map(|c| if fine(c) { c } else { '-' })
        .collect()
}
fn names(workflows: &[Workflow]) -> String {
    let names: Vec<_> = workflows.iter().map(|w| w.file.as_str()).collect();
    match names.as_slice() {
        [most @ .., last] if !most.is_empty() => format!("{} and {last}", most.join(", ")),
        names => names.join(", "),
    }
}

/// A word of a command as it has to be typed, in PowerShell and in others.
fn typed(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=+".contains(c);
    match word.contains(['"', '$', '`', '\\']) {
        true => format!("'{word}'"),
        false if word.is_empty() || !word.chars().all(plain) => format!("\"{word}\""),
        false => word.to_owned(),
    }
}
/// These checks, or the first of them where there are many, and whether it is only one.
fn few(checks: &[String]) -> (String, bool) {
    let some = match checks.len() {
        ..=4 => ticked(checks),
        all => format!("{} and {} more", ticked(&checks[..3]), all - 3),
    };
    (some, checks.len() == 1)
}
fn ticked(checks: &[String]) -> String {
    let checks: Vec<_> = checks.iter().map(|check| tick(check)).collect();
    checks.join(", ")
}
/// The name of a check. A long one is nothing but expressions, mostly.
fn tick(check: &str) -> String {
    match check.len() > 60 && check.contains("${{") {
        true => format!("`{}`", in_general(check)),
        false => format!("`{check}`"),
    }
}

/// `OWNER/NAME` out of the address of a remote on GitHub.
fn repository(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/').trim_end_matches(".git");
    let (host, path) = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?,
        None => url.split_once(':')?,
    };
    let host = host.rsplit('@').next()?.split(':').next()?;
    let host = host.strip_prefix("ssh.").unwrap_or(host);
    let path = path.trim_start_matches('/');
    (host.eq_ignore_ascii_case("github.com") && path.split('/').count() == 2)
        .then(|| path.to_owned())
}
/// The workflows of a checkout, by file name.
fn workflows(place: &Path) -> Result<Vec<Workflow>> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(place) else {
        return Ok(found);
    };
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        if !file.ends_with(".yml") && !file.ends_with(".yaml") {
            continue;
        }
        let text = String::from_utf8(files::read(&path)?)
            .map_err(|_| format!("{} is not UTF-8", path.display()))?;
        found.push(Workflow::read(&file, text));
    }
    found.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(found)
}

/// The workflow or the action that `uses: path` names in the checkout at `root`.
fn used(root: &Path, path: &str) -> Option<Workflow> {
    let path = local(path)?.trim_end_matches('/');
    let files = ["", "/action.yml", "/action.yaml"].map(|end| format!("{path}{end}"));
    let mut files = files.iter().map(|file| file.trim_start_matches('/'));
    let file = files.find(|file| root.join(file).is_file())?;
    let text = String::from_utf8(files::read(&root.join(file)).ok()?).ok()?;
    let flow = file.strip_prefix(PLACE).and_then(|f| f.strip_prefix('/'));
    Some(Workflow::read(flow.unwrap_or(file), text))
}

/// What the rules of the branch, and those of lit's own branches, say.
#[derive(Default)]
struct Rules {
    queue: bool,
    strict: bool,
    linear: bool,
    signed: bool,
    closed: bool,
    pulls: bool,
    checks: bool,
    reviews: bool,
    /// Every conversation on a pull request has to be resolved.
    talks: bool,
    /// What else a pull request has to have, which lit cannot tell by itself.
    others: BTreeSet<String>,
    /// The checks they require, and whether GitHub Actions can be what reports each.
    required: Vec<(String, bool)>,
    /// The merge methods the rules leave.
    methods: Option<Vec<String>>,
    /// The rules that lit's own branches would break.
    own: Vec<String>,
    /// There is protection that only administrators can see all of.
    unseen: bool,
}
fn rules(client: &Client, repository: &str, branch: &str) -> Result<Rules> {
    let read = |path: String| match client.get(&path) {
        // A private repository on a free plan cannot have rules, and only administrators can read
        // the old kind of protection.
        Err(e) if e.contains("Upgrade to GitHub") || path.ends_with("/protection") => {
            Ok(Value::Null)
        }
        Err(e) => Err(format!("Could not read the rules of {branch}: {e}")),
        Ok(found) => Ok(found),
    };
    let of = |branch: &str| {
        let name = encode(branch);
        read(format!(
            "repos/{repository}/rules/branches/{name}?per_page=100"
        ))
    };
    let actions = |app: Option<&Value>| {
        let app = app.and_then(|a| a.number().ok());
        app.is_none_or(|a| a == ACTIONS)
    };
    let check = |c: &Value, app: &str| Some((text(c, "context")?.to_owned(), actions(c.get(app))));
    let mut rules = Rules::default();
    for rule in of(branch)?.array().unwrap_or_default() {
        let how = rule.get("parameters").unwrap_or(&Value::Null);
        let on = |key: &str| how.get(key).is_some_and(Value::truthy);
        match text(rule, "type").unwrap_or("") {
            "merge_queue" => rules.queue = true,
            "required_linear_history" => rules.linear = true,
            "required_signatures" => rules.signed = true,
            "update" => rules.closed = true,
            "required_status_checks" => {
                rules.checks = true;
                rules.strict |= on("strict_required_status_checks_policy");
                let checks = how.get("required_status_checks");
                let checks = checks.and_then(|c| c.array().ok()).unwrap_or_default();
                let checks = checks.iter().filter_map(|c| check(c, "integration_id"));
                rules.required.extend(checks);
            }
            "pull_request" => {
                rules.pulls = true;
                let by_name = how.get("required_reviewers");
                let by_name = by_name.and_then(|r| r.array().ok()).unwrap_or_default();
                rules.reviews |= on("required_approving_review_count")
                    || on("require_code_owner_review")
                    || !by_name.is_empty();
                rules.talks |= on("required_review_thread_resolution");
                if let Some(methods) = how
                    .get("allowed_merge_methods")
                    .and_then(|m| m.array().ok())
                {
                    // Of several rules each one counts.
                    let methods = methods.iter().filter_map(|m| m.string().ok());
                    let before = rules.methods.take();
                    let left = |m: &&str| before.as_ref().is_none_or(|b| b.iter().any(|b| b == m));
                    rules.methods = Some(methods.filter(left).map(str::to_owned).collect());
                }
            }
            kind if OPEN.contains(&kind) => {}
            kind => {
                rules.others.insert(kind.replace('_', " "));
            }
        }
    }
    // Everyone can see the checks that the old kind requires.
    let shown = read(format!("repos/{repository}/branches/{}", encode(branch)))?;
    let on = |v: Option<&Value>, key: &str| v.and_then(|v| v.get(key)).is_some_and(Value::truthy);
    if on(Some(&shown), "protected") {
        rules.queue |= client.merge_queue(repository, branch) == Some(true);
    }
    let shown = shown.get("protection");
    let old = on(shown, "enabled");
    let shown = shown.and_then(|p| p.get("required_status_checks")?.get("checks")?.array().ok());
    let shown = shown.unwrap_or_default().iter();
    rules
        .required
        .extend(shown.filter_map(|c| check(c, "app_id")));
    rules.required.sort();
    rules.required.dedup();
    let classic = read(format!(
        "repos/{repository}/branches/{}/protection",
        encode(branch)
    ))?;
    rules.unseen = old && classic == Value::Null;
    let on = |key: &str| {
        let rule = classic.get(key);
        rule.is_some_and(|r| r.get("enabled").is_none_or(Value::truthy))
    };
    rules.linear |= on("required_linear_history");
    rules.signed |= on("required_signatures");
    rules.closed |= on("restrictions");
    rules.talks |= on("required_conversation_resolution");
    if let Some(checks) = classic.get("required_status_checks") {
        rules.checks = true;
        rules.strict |= checks.get("strict").is_some_and(Value::truthy);
    }
    if let Some(reviews) = classic.get("required_pull_request_reviews") {
        rules.pulls = true;
        let on = |key: &str| reviews.get(key).is_some_and(Value::truthy);
        rules.reviews |= on("required_approving_review_count") || on("require_code_owner_reviews");
    }
    let own = of(&format!("lit/train/{branch}"))?;
    let kinds = own.array().unwrap_or_default().iter();
    let kinds = kinds.filter_map(|r| text(r, "type"));
    let refused: BTreeSet<_> = kinds.filter(|k| REFUSED.contains(k)).collect();
    rules.own = refused.iter().map(|k| k.replace('_', " ")).collect();
    Ok(rules)
}
/// The rules that say nothing about when a pull request may be merged.
const OPEN: [&str; 14] = [
    "creation",
    "deletion",
    "non_fast_forward",
    "commit_message_pattern",
    "commit_author_email_pattern",
    "committer_email_pattern",
    "branch_name_pattern",
    "tag_name_pattern",
    "file_path_restriction",
    "file_extension_restriction",
    "max_file_path_length",
    "max_file_size",
    "copilot_code_review",
    "repository_delete",
];
/// The rules that stop lit where it keeps its records and tests batches: it makes, moves and deletes
/// these branches as it goes, with commits of its own.
const REFUSED: [&str; 17] = [
    "creation",
    "update",
    "deletion",
    "non_fast_forward",
    "pull_request",
    "required_status_checks",
    "required_signatures",
    "required_linear_history",
    "required_deployments",
    "merge_queue",
    "workflows",
    "code_scanning",
    "code_quality",
    "commit_message_pattern",
    "commit_author_email_pattern",
    "committer_email_pattern",
    "branch_name_pattern",
];
impl Rules {
    /// The ways GitHub may merge here.
    fn ways(&self, about: &Value) -> Vec<Way> {
        let may = |setting: &str, method: &str| {
            about.get(setting).is_none_or(Value::truthy)
                && self
                    .methods
                    .as_ref()
                    .is_none_or(|m| m.iter().any(|m| m == method))
        };
        let mut ways = Vec::new();
        if may("allow_merge_commit", "merge") && !self.linear {
            ways.push(Way::Merge);
        }
        if may("allow_squash_merge", "squash") {
            ways.push(Way::Squash);
        }
        ways
    }
    /// What keeps lit from landing on `branch` with nothing but the workflow's own token. `ways`: those
    /// GitHub may merge there.
    fn block(&self, branch: &str, land: Way, ways: &[Way]) -> Vec<String> {
        let mut found = Vec::new();
        if self.queue {
            found.push(format!("{branch} uses GitHub's merge queue, and then GitHub merges nothing outside of it. Remove the rule \"Require merge queue\" to use lit's own queue instead. Or keep it and let lit batch ahead of it, which needs a GitHub App: https://github.com/{HOME}#batch-ahead-of-githubs-merge-queue"));
        }
        if self.closed {
            found.push(format!("Only some people or apps may update {branch}, and a workflow's own token cannot be one of them. Remove that rule (\"Restrict updates\"), or give lit a GitHub App that may bypass it: https://github.com/{HOME}#with-a-github-app"));
        }
        if self.strict && land != Way::Push {
            found.push(format!("{branch} asks for branches to be up to date before merging, so GitHub refuses the second pull request of every batch. Turn off \"Require branches to be up to date before merging\": lit tests the exact result instead, which is what that rule is for."));
        }
        if self.linear && land == Way::Merge {
            found.push(format!("{branch} asks for a linear history, which merge commits are not. Leave out --land merge."));
        } else if land != Way::Push && !ways.contains(&land) {
            found.push(format!("The settings of this repository, or a rule of {branch}, do not allow what --land {} asks for. Leave it out: lit init then takes a way that is allowed.", land.name()));
        }
        if land == Way::Push && (self.pulls || self.checks || self.signed || self.linear) {
            found.push(format!("{branch} has rules that a workflow's own token cannot push past. Leave out --land push: GitHub then merges each pull request, by the same rules as for everyone."));
        }
        if !self.own.is_empty() {
            found.push(format!("A rule of this repository also covers lit's own branches, `lit/...`, where it keeps its state and tests batches ({}). Exclude the pattern `lit/**/*` from that ruleset: Settings, Rules, Rulesets.", self.own.join(", ")));
        }
        found
    }
}
/// The way to land that the branch's history shows, out of those it may use. `log`: its newest
/// commits, each with its parents and title.
fn way(ways: &[Way], log: &str) -> Option<Way> {
    let (mut merges, mut squashes) = (0, 0);
    for line in log.lines() {
        let (parents, title) = line.split_once('\t').unwrap_or((line, ""));
        if parents.contains(' ') {
            merges += 1;
        } else if title.ends_with(')') && title.contains("(#") {
            squashes += 1;
        }
    }
    let usual = if merges > squashes {
        Way::Merge
    } else {
        Way::Squash
    };
    ways.iter().find(|w| **w == usual).or(ways.first()).copied()
}

/// What whoever runs lit init says of the workflows here.
#[derive(Default)]
struct Chosen<'a> {
    /// The workflows that a batch has to pass.
    tests: &'a [&'a str],
    /// The checks it goes without.
    about: &'a [&'a str],
    /// All that was given, as it has to be typed.
    given: String,
}
/// What the workflows and the required checks of a branch are to a batch.
struct Sorted {
    /// The workflows it has to pass.
    tests: Vec<Workflow>,
    /// The others that run for a pull request.
    left: Vec<Workflow>,
    /// The checks that are about a pull request itself, or otherwise nothing a batch can have.
    about: Vec<String>,
    /// Those of them that look at the code, and whether they run for some of what lands, too.
    skipped: BTreeMap<String, bool>,
    /// The names of the other workflows that report one of those.
    also: Vec<String>,
    /// The required checks that no workflow here reports.
    outside: Vec<String>,
    /// Tests only because they go by the name of another.
    twins: Vec<Workflow>,
    /// What keeps every batch from passing, or lets one pass that should not.
    blocked: Vec<String>,
    notes: Vec<String>,
}
/// A batch has to pass the workflows that are named, and those that report what the branch
/// requires. Without any there has to be only one it can be.
fn sort(
    all: &[Workflow],
    named: &Chosen,
    required: &[(String, bool)],
    branch: &str,
) -> Result<Sorted> {
    let running: Vec<_> = all.iter().filter(|w| w.runs_for_pulls(branch)).collect();
    if running.is_empty() {
        return Err(format!("No workflow in {PLACE} runs for pull requests into {branch}, so there is nothing that could tell lit whether a batch is good. Add one first (`on: pull_request`) that runs your tests.").into());
    }
    let chosen = named.tests.iter().map(|name| find(all, name));
    let mut chosen = chosen.collect::<Result<Vec<_>>>()?;
    // These run for a pull request as well, but the way the branch has them.
    let guards = all
        .iter()
        .filter(|w| w.runs_for("pull_request_target", branch));
    let mut about: Vec<String> = named.about.iter().map(|c| c.to_string()).collect();
    let (mut also, mut outside, mut blocked) = (Vec::new(), Vec::new(), Vec::new());
    // What the branch requires is only left out by its whole name.
    let by_name = |check: &str| {
        let mut named = named.about.iter().filter(|said| !said.contains('*'));
        named.any(|said| stands_for(said, "", check))
    };
    let by_file = |w: &Workflow, check: &str| {
        let mut named = named.about.iter();
        named.any(|said| w.goes_with(said, check))
    };
    for (check, actions) in required {
        let by = running.iter().filter_map(|w| Some((*w, w.reports(check)?)));
        // Without the code of the pull request a guard says nothing about that.
        let guard = |w| match Workflow::reports(w, check)? {
            About::Unsaid => Some((w, About::Pull)),
            about => Some((w, about)),
        };
        let by = by.chain(guards.clone().filter_map(guard));
        let by: Vec<_> = by.filter(|_| *actions).collect();
        let excepted = by_name(check);
        let left = by.iter().filter(|(w, _)| !by_file(w, check));
        if !excepted && left.clone().next().is_none() && !by.is_empty() {
            return Err(format!("{branch} requires `{check}`, whichever workflow it is from. If a batch may go without it, run lit init with --pr-check {}: neither a file in front of the name nor a `*` in it is enough for that.", typed(check)).into());
        }
        // Those that start for something else than a new commit, such as a label.
        let late = all
            .iter()
            .filter(|w| *actions && w.reports(check).is_some());
        let late: Vec<_> = late.filter(|_| by.is_empty()).collect();
        // What looks at the code is the test. Another can stand in for that where it has nothing to
        // do, and says yes to everything.
        let real = |(w, about): &&(&Workflow, About)| *about != About::Pull && !w.idle(check);
        let any = left.clone().any(|one| real(&one));
        match left.clone().map(|(_, about)| *about).max() {
            Some(most) if most != About::Pull && !excepted => {
                for one in left {
                    let (w, its) = *one;
                    if real(&one) || !any && its == most {
                        chosen.push(w);
                        continue;
                    }
                    also.push(w.name.clone());
                    if its == About::Pull {
                        about.push(format!("{}/{check}", w.file));
                    }
                }
            }
            None if !excepted && late.is_empty() => outside.push(check.clone()),
            None if !excepted => {
                let test = |w: &&Workflow| chosen.iter().any(|test| test.file == w.file);
                if !late.iter().any(test) {
                    let late: Vec<_> = late.into_iter().cloned().collect();
                    let it = if late.len() == 1 { "that" } else { "one" };
                    blocked.push(format!("{branch} requires `{check}` from {}, which does not start for every pull request. If a batch has to pass it, name {it} with --test. If a batch may go without it, run lit init with --pr-check {}.", names(&late), typed(check)));
                }
            }
            _ => {
                about.push(check.clone());
                let by = by.into_iter().map(|(w, _)| w);
                also.extend(by.chain(late).map(|w| w.name.clone()));
            }
        }
    }
    if chosen.is_empty() {
        let most = running.iter().map(|w| w.about()).max();
        let most = most.filter(|about| *about != About::Pull);
        let mut code = running.iter().filter(|w| Some(w.about()) == most);
        chosen.extend(code.next());
        // If a batch cannot have the only one, another may be meant.
        let sure = chosen.iter().any(|w| !w.tests().is_empty()) || running.len() == 1;
        if chosen.is_empty() || !sure || code.next().is_some() {
            return Err(which(&running, branch, &named.given).into());
        }
    }
    let mut seen = BTreeSet::new();
    chosen.retain(|w| seen.insert(w.file.as_str()));
    // lit tells workflows apart by their names.
    let twin = |w: &&Workflow| {
        !seen.contains(w.file.as_str()) && chosen.iter().any(|test| test.name == w.name)
    };
    if let Some(w) = guards.clone().find(twin) {
        return Err(format!("{} is called `{}` like one of the tests, and lit tells workflows apart by their names. Give it another `name:` first, then run lit init again.", w.file, w.name).into());
    }
    let twins: Vec<_> = running.iter().copied().filter(twin).collect();
    seen.extend(twins.iter().map(|w| w.file.as_str()));
    chosen.extend(&twins);
    // lit lands nothing for which a job has run that its batch went without.
    let mut skipped = BTreeMap::new();
    let mut notes = Vec::new();
    for said in named.about {
        let known = |w: &Workflow| w.knows(said);
        let requires = required.iter().any(|(r, _)| stands_for(said, "", r));
        if !requires && !all.iter().any(known) {
            notes.push(format!("No job here goes by `{said}`, and {branch} requires no check of that name. See that it is spelt as a pull request shows it."));
        }
    }
    let mut waits = BTreeMap::<_, Vec<String>>::new();
    let too = "run where `github.event_name == 'workflow_dispatch'` too";
    let let_run = format!("Let it {too}");
    let had: Vec<_> = chosen.iter().map(|w| (*w, w.tests())).collect();
    // The workflows of which a batch goes without a test where `pr-checks` has `said`.
    let lose = |said: &str| -> Vec<Workflow> {
        let lost = had.iter().filter(|(w, tests)| {
            let mut tests = tests.iter();
            tests.any(|test| w.goes_with(said, test))
        });
        lost.map(|(w, _)| (*w).clone()).collect()
    };
    for (w, tests) in &had {
        let before = blocked.len();
        let excepted = |check: &str| by_file(w, check);
        // Another job of that name in the same workflow makes up for it.
        let missing = |check: &str| !excepted(check) && !tests.iter().any(|test| test == check);
        let tested = |check: &str| had.iter().any(|(_, all)| all.iter().any(|t| t == check));
        // The checks that the branch requires and this job reports. One that a test has by its whole
        // name is that one's.
        let requires = |name: &str| -> Vec<String> {
            let checks = required.iter().map(|(check, _)| check);
            let its = checks.filter(|r| goes_by(name, r) && (*r == name || !tested(r)));
            its.cloned().collect()
        };
        let is = |name: &str| !requires(name).is_empty();
        // What the branch requires of a job: its own check, or that of one that waits for it.
        let asked = |check: &str| {
            let mut waits = w.waiting(check).into_iter().map(|waits| waits.check);
            match is(check) {
                true => Some(format!("{branch} requires {}", ticked(&requires(check)))),
                false => waits
                    .find(|name| is(name))
                    .map(|name| format!("{branch} requires `{name}`, which waits for `{check}`")),
            }
        };
        // What has a batch go without a job. It is an error where that takes a test along.
        let alone = |check: &str| {
            let name = in_general(check);
            // The branch asks for it by its name, whichever workflow it is from, and a `*` is not
            // enough for that.
            let star = name.contains('*');
            let mut said = if star { requires(check) } else { vec![] };
            if !star && is(check) && !tested(check) || lose(&name).is_empty() {
                said.push(name);
                return Ok(said);
            }
            let of_one = format!("{}/{name}", w.file);
            let fine = lose(&of_one).is_empty();
            said.push(of_one);
            match fine {
                true => Ok(said),
                false => Err(said),
            }
        };
        let options = |check: &str| -> String {
            let (Ok(said) | Err(said)) = alone(check);
            let said = said.iter().map(|said| typed(said));
            said.map(|said| format!(" --pr-check {said}")).collect()
        };
        let without = |check: &str, what: &str| {
            let said = options(check);
            format!("Or if a batch may go without {what}, run lit init with{said}")
        };
        let same = |said: &[String]| {
            let is = |test: &&String| said.iter().any(|said| w.goes_with(said, test));
            let same = tests.iter().filter(is);
            let (few, one) = few(&same.cloned().collect::<Vec<_>>());
            let goes = if one { "goes" } else { "go" };
            format!("to lit {few} {goes} by the same name, and a batch has to pass that")
        };
        let only = w.pulls_only(branch).into_iter();
        let only: Vec<_> = only.filter(|only| !tests.contains(&only.check)).collect();
        // Those that would run if another of them did are settled with that.
        let holds = only.iter().filter(|only| {
            let mut held = only.holds.iter();
            !excepted(&only.check) && held.any(|(_, code)| *code)
        });
        let held: BTreeSet<_> = holds.flat_map(|only| &only.holds).collect();
        let held: BTreeSet<_> = held.into_iter().map(|(name, _)| name).collect();
        let mut lost = BTreeMap::<_, Vec<String>>::new();
        for only in only.iter().filter(|only| !held.contains(&only.check)) {
            let (check, file) = (&only.check, &only.file);
            for other in w.waiting(check).into_iter().filter(|w| w.notices) {
                if other.runs != Some(false) && !excepted(&other.check) {
                    let of = waits.entry((other.check, other.file)).or_default();
                    of.push(check.to_owned());
                }
            }
            if excepted(check) {
                continue;
            }
            let runs = format!(
                "The job {} in {file} runs for pull requests and not for a batch, by an `if:`",
                tick(check)
            );
            let held = only.holds.iter().filter(|(_, code)| *code);
            let held: Vec<_> = held.map(|(name, _)| name.clone()).collect();
            let asked = asked(check).filter(|_| only.about != About::Pull);
            if !held.is_empty() {
                let (few, one) = few(&held);
                let does = if one { "does" } else { "do" };
                blocked.push(format!(
                    "{runs}, and without it {few} {does} nothing there. {let_run}. {}.",
                    without(check, "all of these")
                ));
            } else if let Some(asked) = asked {
                blocked.push(format!("{asked}, and by an `if:` in {file} that job runs for pull requests and not for a batch. {let_run}. {}.", without(check, "it")));
            } else if only.tests && !tests.is_empty() {
                lost.entry(file).or_default().push(check.clone());
            } else {
                match alone(check) {
                    Ok(said) => {
                        if only.about != About::Pull {
                            skipped.extend(said.iter().map(|said| (said.clone(), only.lands)));
                        }
                        about.extend(said);
                    }
                    Err(said) => blocked.push(format!(
                        "{runs}, and {}. {let_run}, or give it another `name:`. {}.",
                        same(&said),
                        without(check, "both")
                    )),
                }
            }
        }
        for (file, checks) in lost {
            let (few, one) = few(&checks);
            let (job, runs, it) = match one {
                true => ("job", "runs", "it"),
                false => ("jobs", "run", "them"),
            };
            let also = match (w.has("merge_group"), w.runs_for("push", branch)) {
                (true, _) => " and in GitHub's merge queue",
                (_, true) => " and for pushes",
                _ => "",
            };
            let said: String = checks.iter().map(|check| options(check)).collect();
            blocked.push(format!("The {job} {few} in {file} {runs} for pull requests{also}, and by an `if:` not for a batch, so lit would land what never passed {it} together. Let {it} {too}. Or if a batch may go without {it}, run lit init with{said}."));
        }
        // These run for a batch too, and find no pull request there.
        for (check, serves) in w.pulls_too() {
            let waiting = w.waiting(&check).into_iter();
            let waiting = waiting.filter(|w| w.runs != Some(false) && (serves || w.notices));
            let waiting: Vec<_> = waiting.map(|w| w.check).collect();
            let (few, one) = few(&waiting);
            let waits = format!("{few} {}", if one { "waits" } else { "wait" });
            if serves {
                notes.push(format!("{} in {} looks at the pull request itself, it seems, and a batch has none. {waits} for it. See that it passes without one and lets them run.", tick(&check), w.file));
                continue;
            }
            if !missing(&check) {
                continue;
            }
            let why = format!("{} in {} is about the pull request itself, it seems, and a batch has none. Let it only run where `github.event_name == 'pull_request'`", tick(&check), w.file);
            match alone(&check) {
                Ok(said) => about.extend(said),
                Err(said) => {
                    blocked.push(format!(
                        "{why}, and give it another `name:`, since {}. {}.",
                        same(&said),
                        without(&check, "both")
                    ));
                    continue;
                }
            }
            if !waiting.is_empty() {
                notes.push(format!(
                    "{why}, and see that a batch passes with that job skipped: {waits} for it."
                ));
            }
        }
        let mut queued = BTreeMap::<_, Vec<String>>::new();
        for only in w.queue_only(branch) {
            let (check, file) = (&only.check, only.file.clone());
            match asked(check).filter(|_| missing(check)) {
                Some(asked) => blocked.push(format!("{asked}, and that job only runs for GitHub's merge queue, by an `if:` in {file}, so nothing would run it any more. {let_run}. {}.", without(check, "it"))),
                None if missing(check) => queued.entry(file).or_default().push(only.check),
                None => (),
            }
        }
        for (file, checks) in queued {
            let (few, one) = few(&checks);
            let (runs, it) = if one { ("runs", "it") } else { ("run", "them") };
            notes.push(format!("{few} only {runs} for GitHub's merge queue, by an `if:` in {file}, so nothing would run {it} any more. Let {it} {too}, if a batch has to pass {it}."));
        }
        let mut may_fail = BTreeMap::<_, Vec<String>>::new();
        for (check, file, sure) in w.excused(branch) {
            if !excepted(&check) {
                may_fail.entry((file, sure)).or_default().push(check);
            }
        }
        for ((file, sure), checks) in may_fail {
            let (few, one) = few(&checks);
            let has = if one { "has" } else { "have" };
            let (list, holds, would) = match sure {
                true => (&mut blocked, "holds", "would"),
                false => (&mut notes, "can hold", "could"),
            };
            list.push(format!("{few} in {file} {has} a `continue-on-error:` that {holds} for a batch and not for a pull request, so lit {would} land what fails there. Have it hold only where `github.event_name != 'workflow_dispatch'` too."));
        }
        if blocked.len() == before && w.about() != About::Pull && tests.is_empty() {
            blocked.push(format!("By their `if:`, the jobs of {} that test the code do not run for a batch, so lit would land what nobody tested together. Let them {too}.", w.file));
        }
    }
    for ((name, file), of) in waits {
        let (is, them) = match of.len() {
            1 => ("a job that is", "it"),
            _ => ("jobs that are", "them"),
        };
        notes.push(format!("`{name}` in {file} waits for {}, and a batch goes without {them}. See that it passes with {is} skipped, or no batch does.", few(&of).0));
    }
    let queued = all.iter().filter(|w| {
        let pulls = w.runs_for_pulls(branch) || w.has("pull_request_target");
        w.has("merge_group") && !pulls && !seen.contains(w.file.as_str())
    });
    let queued: Vec<_> = queued.cloned().collect();
    if !queued.is_empty() {
        let (runs, one) = match queued.len() {
            1 => ("runs", "it tests"),
            _ => ("run", "one of them tests"),
        };
        notes.push(format!("{} only {runs} for GitHub's merge queue, so for a batch of lit nothing does. If {one} the code, name it with --test.", names(&queued)));
    }
    about.sort();
    about.dedup();
    for check in &about {
        let lost = lose(check);
        if !lost.is_empty() {
            notes.push(format!("With `{check}` in `pr-checks` lit lands a batch whatever a job of that name in {} says, and it seems to look at the code. If it has to pass, take that out there, or give the job another `name:` where only that one is meant to.", names(&lost)));
        }
    }
    let known = |w: &&&Workflow| {
        seen.contains(w.file.as_str()) || about.iter().any(|said| w.has_check(said, branch))
    };
    let left = running.iter().filter(|w| !known(w));
    Ok(Sorted {
        left: left.map(|w| (*w).clone()).collect(),
        tests: chosen.into_iter().cloned().collect(),
        about,
        skipped,
        also,
        outside,
        twins: twins.into_iter().cloned().collect(),
        blocked,
        notes,
    })
}
/// Asks which of the workflows that run for a pull request a batch has to pass. `given`: the options
/// that were there.
fn which(running: &[&Workflow], branch: &str, given: &str) -> String {
    let most = running.iter().map(|w| w.file.len()).max().unwrap_or(0);
    let row = |w: &&Workflow| {
        let about = match w.about() {
            About::Pull => " (about the pull request itself, it seems, which a batch cannot pass)",
            _ if w.tests().is_empty() => " (runs for pull requests alone, by an `if:`)",
            About::Unsaid => " (lit cannot tell whether it looks at the code)",
            About::Code => "",
        };
        format!("  {:most$}  {}{about}\n", w.file, w.name)
    };
    let rows: String = running.iter().map(row).collect();
    let test = |w: &&&Workflow| format!(" --test {}", typed(&w.file));
    let can = running
        .iter()
        .filter(|w| w.about() != About::Pull && !w.tests().is_empty());
    let code: String = can
        .clone()
        .filter(|w| w.about() == About::Code)
        .map(|w| test(&w))
        .collect();
    let how = match (code.as_str(), can.clone().next()) {
        ("", None) => "As far as lit can tell, none of them would test a batch. If one does, name it with --test. Otherwise let the jobs that test the code run where `github.event_name == 'workflow_dispatch'` too, or add a workflow for that (`on: [pull_request, workflow_dispatch]`), and name that.".to_owned(),
        ("", Some(w)) => format!("Say which of them a batch has to pass, with one --test for each:\n  lit init{given}{}", test(&w)),
        _ => format!("Say which of them a batch has to pass, with one --test for each. For all that look at the code and that a batch can have:\n  lit init{given}{code}"),
    };
    format!("These workflows run for pull requests into {branch}:\n{rows}{how}")
}
/// The file that `name` names, with or without where it is.
fn file_of(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}
fn find<'a>(all: &'a [Workflow], name: &str) -> Result<&'a Workflow> {
    let file = file_of(name);
    all.iter()
        .find(|w| w.file == file)
        .ok_or_else(|| format!("There is no workflow {PLACE}/{file}.").into())
}
/// The workflows to start after a landing: those `named`, and those a push to the branch starts. lit
/// can only start one as if by hand, and leaves out what would do something else then.
fn after(
    all: &[Workflow],
    tests: &[Workflow],
    named: &[&str],
    branch: &str,
    private: bool,
    notes: &mut Vec<String>,
) -> Result<Vec<Workflow>> {
    let named = named.iter().map(|name| Ok(find(all, name)?.file.as_str()));
    let named = named.collect::<Result<BTreeSet<_>>>()?;
    let test = |w: &Workflow| tests.iter().any(|t| t.file == w.file);
    let (mut found, mut some) = (Vec::new(), Vec::new());
    for w in all {
        let input = w.needs_input("workflow_dispatch");
        if named.contains(w.file.as_str()) {
            if input {
                return Err(format!("{} asks for an input when it is started by hand, and lit gives it none after a landing. Give that input a default first.", w.file).into());
            }
            if w.rests(Event::Landing(branch)) {
                return Err(format!("lit starts {} as if by hand after a landing, and by their `if:` none of its jobs runs then. Let them run where `github.event_name == 'workflow_dispatch'` too, or leave it out of --after.", w.file).into());
            }
            found.push(w.clone());
        } else if !w.runs_for("push", branch) {
        } else if input {
            notes.push(format!("{} runs for pushes to {branch}. GitHub does not start it for what a workflow's own token lands, and lit cannot, because it asks for an input. Give that a default and name it with --after if it matters.", w.file));
        } else if filtered(w, "push") {
            some.push(w.clone());
        } else if test(w) && private && !w.follows_a_push(branch) {
            notes.push(format!("{} will not run again on {branch} after a landing, which saves minutes: what lands has passed it already. If its runs there matter, for a badge, a cache or something it publishes, name it with --after.", w.file));
        } else if w.rests(Event::Push(branch)) {
        } else if w.rests(Event::Landing(branch)) {
            notes.push(format!("{} runs for pushes to {branch}, which GitHub does not start for what a workflow's own token lands. lit could only start it as if by hand, and by their `if:` none of its jobs runs then. If they matter, let them run where `github.event_name == 'workflow_dispatch'` too, and run lit init again. Otherwise nothing runs them there any more.", w.file));
        } else {
            let (more, filled) = (w.landings_only(branch), w.filled());
            let why = match (more.as_slice(), filled.as_slice()) {
                ([], []) => {
                    found.push(w.clone());
                    continue;
                }
                ([], filled) => format!("GitHub then fills in {}", few(filled).0),
                (more, _) => format!("that also runs {}", few(more).0),
            };
            notes.push(format!("{} runs for pushes to {branch}, which GitHub does not start for what a workflow's own token lands. lit could only start it as if by hand, and {why}. Name it with --after if that is what a landing should do. Otherwise nothing runs it there.", w.file));
        }
    }
    if !some.is_empty() {
        let (runs, is, it) = match some.len() {
            1 => ("runs", "it is", "it"),
            _ => ("run", "each is", "one"),
        };
        notes.push(format!("{} {runs} for pushes to {branch} that change certain files. GitHub starts nothing for what a workflow's own token lands, and lit cannot tell when {is} due. Name {it} with --after if it may run after every landing.", names(&some)));
    }
    let runs = |w: &&Workflow| w.runs_for("push", branch) || named.contains(w.file.as_str());
    let mut ran: Vec<_> = all.iter().filter(runs).collect();
    let waits = |w: &&Workflow| {
        let pulls = w.text.contains("workflow_run.event == 'pull_request'");
        !pulls && !named.contains(w.file.as_str())
    };
    let (mut heard, mut at) = (BTreeMap::<_, Vec<_>>::new(), 0);
    // Others can wait for one that waits.
    while let Some(first) = ran.get(at).copied() {
        let next = all.iter().filter(|w| w.follows(&first.name, branch));
        for w in next.filter(waits) {
            heard.entry(&w.file).or_default().push(first.clone());
            if !ran.iter().any(|known| known.file == w.file) {
                ran.push(w);
            }
        }
        at += 1;
    }
    for (file, first) in heard {
        notes.push(format!("{file} starts when {} has run on {branch}. GitHub does not start it after a landing by lit, whose runs come from a workflow's own token. If it matters, make it work when started by hand (`workflow_dispatch:`) and name it with --after.", names(&first)));
    }
    Ok(found)
}
/// What may go differently when lit starts `w` after a landing.
fn landed(w: &Workflow, branch: &str) -> Option<String> {
    let push = w.runs_for("push", branch);
    let (usual, before) = match push {
        true => (vec!["push".to_owned()], Event::Push(branch)),
        false => (w.starts(), Event::Other),
    };
    if usual.is_empty() {
        return None; // it is made to be started by hand
    }
    let events = [(before, Event::Landing(branch))];
    let input = w.takes_input("workflow_dispatch").then_some("inputs.");
    let lines = lines(w, &PUSH, input, &events, false);
    if lines.is_empty() {
        return None;
    }
    let only = w.pushes_only(branch);
    let only = match few(&only) {
        _ if only.is_empty() => String::new(),
        (only, true) => format!(" {only} is skipped then. Let it run for that event too."),
        (only, false) => format!(" {only} are skipped then. Let them run for that event too."),
    };
    let inputs = match input {
        Some(_) => ", and its inputs are what they are by default",
        None => "",
    };
    let actor = match lines.iter().any(|line| actor(line)) {
        true => ", as `github-actions[bot]`",
        false => "",
    };
    Some(format!("After a landing on {branch}, lit starts {} with the event `workflow_dispatch`{actor}, not {}{inputs}.{only} Check:\n{}", w.file, ticked(&usual), quote(&lines)))
}
/// Whether `line` asks who started the workflow.
fn actor(line: &str) -> bool {
    let has = |words: &[&str]| words.iter().any(|word| line.contains(word));
    has(&ACTOR) && has(&ASKED)
}
fn filtered(w: &Workflow, event: &str) -> bool {
    let paths = ["paths", "paths-ignore"];
    paths.iter().any(|p| !w.filter(event, p).is_empty())
}
/// The lines of `w`, and of what it uses of the repository, that name one of `words`, or in `w`
/// itself the word `own`: where there are `events`, those that tell the two of some pair apart.
/// `named`: with the name of the file, also for those of `w`.
fn lines(
    w: &Workflow,
    words: &[&str],
    own: Option<&str>,
    events: &[(Event, Event)],
    named: bool,
) -> Vec<String> {
    let mut found = Vec::new();
    for part in w.files() {
        let here = part.file == w.file;
        let words: Vec<_> = words.iter().copied().chain(own.filter(|_| here)).collect();
        let groups = part.groups();
        let mut lines = part.naming(&words);
        let mut who = part.naming(&ACTOR);
        who.retain(|(n, line)| {
            let minds = |(_, event): &(Event, Event)| Workflow::minds(line, *event);
            let new = !lines.iter().any(|(known, _)| known == n);
            new && actor(line) && events.iter().any(minds)
        });
        lines.append(&mut who);
        lines.sort();
        lines.retain(|(_, line)| {
            let line = line.trim_start_matches("group:").trim();
            let line = line.trim_start_matches("concurrency:").trim();
            let line = line.trim_matches(['"', '\'']);
            !groups.iter().any(|group| group.said == line)
        });
        if !events.is_empty() {
            // Whoever uses it fills in its inputs.
            let called = |event| Event::Called(event, None);
            let inner: Vec<_> = events.iter().map(|(a, b)| (called(a), called(b))).collect();
            lines = Workflow::telling(lines, if here { events } else { &inner });
        }
        let place = match here && !named {
            true => String::new(),
            false => format!("{}, ", part.file),
        };
        found.extend(lines.iter().map(|(n, line)| {
            let line: String = line.chars().take(110).collect();
            format!("{place}line {n}: {line}")
        }));
    }
    found
}
fn quote(lines: &[String]) -> String {
    let mut said: Vec<_> = lines.iter().take(12).map(|l| format!("    {l}")).collect();
    if lines.len() > 12 {
        said.push(format!("    and {} more", lines.len() - 12));
    }
    said.join("\n")
}
/// Sees to it that the tests of one batch do not cancel each other or those of the next. Says what it
/// changed for that, and what keeps every batch from passing. In a batch lit's own workflow calls
/// them all, so `github.workflow` is one word for all of them. One can be there several times, since
/// several others call it.
fn apart(tests: &mut [Workflow], notes: &mut Vec<String>) -> (Vec<(String, String)>, Vec<String>) {
    // Whether each of the groups in the other tests that are the same as `here` cancels.
    let shared = |tests: &[Workflow], i: usize, here: &str| -> Vec<Option<bool>> {
        let others = tests.iter().enumerate().filter(|(j, _)| *j != i);
        let others = others.flat_map(|(_, t)| t.groups());
        let same = others.filter(|group| group.here == here);
        same.map(|group| group.cancels).collect()
    };
    let mut changed = Vec::new();
    let mut change = |w: &Workflow, how: String| {
        if !changed.contains(&(w.file.clone(), how.clone())) {
            changed.push((w.file.clone(), how));
        }
    };
    for w in tests.iter_mut() {
        if w.part_groups() {
            change(w, "put `|| github.ref` in its concurrency group, since batches have no pull request to tell them apart".to_owned());
        }
    }
    let twins: Vec<_> = (0..tests.len())
        .filter(|i| {
            let mut own = tests[*i].groups().into_iter();
            own.any(|group| !shared(tests, *i, &group.here).is_empty())
        })
        .collect();
    for i in twins {
        let w = &mut tests[i];
        let name = stem(&w.file);
        if w.name_groups(&name) {
            change(w, format!("put `{name}-` in front of `github.workflow` in its concurrency group, since that is `lit` for everything a batch runs"));
        }
    }
    let mut blocked = Vec::new();
    for (i, w) in tests.iter().enumerate() {
        for group in w.groups() {
            let at = format!("the concurrency group `{}` of {}", group.said, w.file);
            let instead = match tests.iter().filter(|t| t.file == w.file).count() {
                1 => format!("Use `{}-${{{{ github.ref }}}}` instead", stem(&w.file)),
                _ => "Several of them call it, so give each of those a group instead".to_owned(),
            };
            let others = shared(tests, i, &group.here);
            let own = own_group(&group.here);
            let cancels = |how: &Option<bool>| *how != Some(false);
            // Of several that wait in a group, GitHub cancels all but one.
            let several = others.len() > 1 || others.iter().any(cancels) || cancels(&group.cancels);
            let (sure, why) = if group.here.trim().is_empty() {
                let why = format!("For a batch, {at} is empty, which GitHub refuses. {instead}.");
                (true, why)
            } else if !own && cancels(&group.cancels) {
                let why = format!(
                    "All batches would share {at}, and each would stop the one before. {instead}."
                );
                (group.cancels.is_some(), why)
            } else if !own && !group.queues {
                (false, format!("All batches would share {at}: one runs at a time, and of those that wait GitHub keeps only the newest. {instead}, or add `queue: max` to it if they have to take turns."))
            } else if own && several && !others.is_empty() {
                let why = format!(
                    "The tests of a batch would share {at}, and stop each other. {instead}."
                );
                (true, why)
            } else if own && !others.is_empty() {
                (false, format!("The tests of a batch would share {at}, and run one after the other. {instead}."))
            } else {
                continue;
            };
            // Whoever calls it can give each another input.
            match sure && group.runs.is_some() && !group.here.contains("<inputs.") {
                true => blocked.push(why),
                false => notes.push(why),
            }
        }
    }
    (changed, blocked)
}
/// What keeps every batch from passing although each of its `tests` passes for a pull request: a batch
/// runs them all in one run.
fn clashes(tests: &[Workflow], branch: &str, notes: &mut Vec<String>) -> Vec<String> {
    let mut blocked = Vec::new();
    let mut tell = |sure: bool, why: String| match sure {
        true => blocked.push(why),
        false => notes.push(why),
    };
    let mut uploads = BTreeMap::<String, BTreeMap<&str, bool>>::new();
    let (mut files, mut blind) = (BTreeSet::new(), BTreeMap::new());
    for test in tests {
        files.extend(test.calls(test.batch()).iter().map(|w| w.file.clone()));
        for (name, sure) in test.uploads() {
            let by = uploads.entry(name).or_default();
            *by.entry(&test.file).or_default() |= sure;
        }
        let jobs = test.blind().into_iter();
        blind.extend(jobs.map(|(job, file, sure)| ((file, job), sure)));
    }
    for (name, by) in uploads.iter().filter(|(_, by)| by.len() > 1) {
        let who: Vec<_> = by.keys().map(|file| (*file).to_owned()).collect();
        // A `*` stands for the name of a file.
        let same = of_the_run(name) && !name.contains('*');
        let sure = same && by.values().filter(|sure| **sure).count() > 1;
        let how = match same {
            true => "that name once, so all but the first would fail",
            false => "each name once, so where two come to the same the second fails",
        };
        let name = name.replace("<of this batch>", "");
        let name = name.replace('<', "${{ ").replace('>', " }}");
        tell(sure, format!("{} each upload an artifact called `{name}`. A batch runs them in one run, which can have {how}. Give each a name of its own.", ticked(&who)));
    }
    for test in tests {
        let others = tests.iter().filter(|other| other.file != test.file);
        let others: Vec<_> = others
            .filter(|w| !w.uploads().is_empty())
            .cloned()
            .collect();
        let jobs = test.fetches_all();
        if !jobs.is_empty() && !others.is_empty() {
            let (few, one) = few(&jobs);
            let gets = if one { "downloads" } else { "download" };
            tell(false, format!("{few} in {} {gets} all artifacts of the run, and in a batch those of {} are among them. If these get in the way, say with `name:` or `pattern:` which it needs.", test.file, names(&others)));
        }
    }
    for ((file, job), sure) in blind {
        tell(sure, format!("`{job}` in {file} finds out what changed without the code being there. For a pull request the action asks GitHub, but for a batch it asks Git and fails. Put a step with `uses: actions/checkout` before it (with `fetch-depth: 0`, so that it sees all since {branch})."));
    }
    if files.len() > 50 {
        tell(true, format!("A batch would run {} workflows, those that the tests call among them, and GitHub lets one call no more than 50. Name fewer with --test, or put some together.", files.len()));
    }
    blocked
}
/// What may go differently when `tests` run for a batch.
fn doubts(tests: &[Workflow], branch: &str) -> Vec<String> {
    let mut found = Vec::new();
    let some = |which: &dyn Fn(&Workflow) -> bool| -> Vec<Workflow> {
        tests.iter().filter(|w| which(w)).cloned().collect()
    };
    // Those with lines to look at, and these lines.
    let told = |of: &dyn Fn(&Workflow, bool) -> Vec<String>| {
        let those = some(&|w| !of(w, false).is_empty());
        let mut seen = BTreeSet::new();
        let lines = those.iter().filter_map(|w| {
            let mut lines = of(w, those.len() > 1);
            lines.retain(|line| seen.insert(line.clone()));
            (!lines.is_empty()).then(|| quote(&lines))
        });
        let lines: Vec<_> = lines.collect();
        (those.len(), names(&those), lines.join("\n"))
    };
    for w in some(&|w| w.needs_input("workflow_call")) {
        found.push(format!("{} asks for inputs when another workflow calls it. Fill them in under `with:` in its job in {FILE}.", w.file));
    }
    let filter = some(&|w| filtered(w, "pull_request"));
    match filter.as_slice() {
        [] => {}
        [w] => found.push(format!("{0} only runs for pull requests that change certain files. A batch has no such filter: all of {0} runs for each.", w.file)),
        several => found.push(format!("{} only run for pull requests that change certain files. A batch has no such filter: all of them run for each.", names(several))),
    }
    let (count, files, lines_) = told(&|w, named| {
        // What only GitHub's queue ran has to run for a batch too.
        let queue = w.has("merge_group").then_some(Event::Queue(branch));
        let events = w.pulls(branch).into_iter().chain(queue);
        let events: Vec<_> = events.map(|event| (event, w.batch())).collect();
        lines(w, &PULL, None, &events, named)
    });
    if count > 0 {
        let (runs, it, does) = match count {
            1 => ("runs", "it", "does"),
            _ => ("run", "they", "do"),
        };
        let actor = match lines_.lines().any(actor) {
            true => ", started by `github-actions[bot]`,",
            false => "",
        };
        found.push(format!("For a batch, {files} {runs} with the event `workflow_dispatch`{actor} on a branch `lit/flight/...`, and there is no pull request to read. What {it} {does} for pull requests only is skipped then, and what {it} {does} for everything else, such as publishing, would run. Check:\n{lines_}"));
    }
    for (file, unsaid) in tests.iter().map(|w| (&w.file, w.unsaid())) {
        let (does, it) = match unsaid.len() {
            0 => continue,
            1 => ("tests the code or looks", "it"),
            _ => ("test the code or look", "each of them"),
        };
        // What would stand for too much is no good example.
        let named = unsaid.iter().find(|name| !name.contains("${{"));
        let named = named.or(unsaid.iter().find(|name| !name.starts_with("${{")));
        let named = named.map_or(String::new(), |name| {
            let mut name = in_general(name);
            // Another test can have one of that name.
            if tests.iter().any(|w| w.file != *file && w.knows(&name)) {
                name = format!("{file}/{name}");
            }
            let name = typed(&name);
            format!(" If it is about that, run lit init with --pr-check {name}.")
        });
        found.push(format!("lit cannot tell whether {} in {file} {does} at the pull request itself. A batch has to pass {it}, and has no pull request.{named}", few(&unsaid).0));
    }
    let sign = tests.iter().map(|w| (&w.file, w.signs_in()));
    let sign: Vec<_> = sign.filter(|(_, jobs)| !jobs.is_empty()).collect();
    if !sign.is_empty() {
        let (uses, asks) = match sign.as_slice() {
            [(_, jobs)] if jobs.len() == 1 => ("uses", "asks"),
            _ => ("use", "ask"),
        };
        let jobs = sign
            .iter()
            .map(|(file, jobs)| format!("{} in {file}", few(jobs).0));
        let jobs: Vec<_> = jobs.collect();
        found.push(format!("{} {uses} an environment, or {asks} GitHub for a token that says who it is (`id-token: write`). A batch runs on a branch `lit/flight/{branch}/...` and not for a pull request, so whoever lets these in, the environment or the cloud, has to allow `lit/flight/{branch}/*` too.", jobs.join(", ")));
    }
    let calls = tests.iter().flat_map(|w| w.calls(w.batch()));
    let unread: BTreeSet<_> = calls.flat_map(|w| w.unread()).collect();
    if !unread.is_empty() {
        let unread: Vec<_> = unread.into_iter().map(str::to_owned).collect();
        found.push(format!("The tests call {}, which lit init cannot look into. For a batch that runs with the event `workflow_dispatch`, without a pull request to read. See that it tests everything then and publishes nothing.", ticked(&unread)));
    }
    let (count, files, lines_) = told(&|w, named| match w.takes_input("workflow_call") {
        true => lines(w, &[], Some("inputs."), &[], named),
        false => vec![],
    });
    if count > 0 {
        let does = if count == 1 { "it does" } else { "they do" };
        found.push(format!(
            "lit gives {files} no inputs for a batch. Check what {does} then:\n{lines_}"
        ));
    }
    let (count, files, lines_) = told(&|w, named| lines(w, &CHANGES, None, &[], named));
    if count > 0 {
        let works = if count == 1 { "works" } else { "work" };
        found.push(format!("{files} {works} out what changed. For a batch that has to be everything since `origin/{branch}`, not only its last commit. Check:\n{lines_}"));
    }
    found
}
/// The release of lit that the workflow runs: the one this binary is, or else the newest.
fn release(client: &Client) -> Result<Release> {
    let own = env!("LIT_BUILD_VERSION");
    let which = match own.starts_with('v') {
        true => format!("tags/{own}"),
        false => "latest".into(),
    };
    let failed = |e: String| format!("Could not look up the release of lit to use: {e}");
    let found = client
        .get(&format!("repos/{HOME}/releases/{which}"))
        .map_err(failed)?;
    let tag = found.field("tag_name")?.string()?.to_owned();
    let numbers = tag.trim_start_matches('v').split('.');
    let numbers: Option<Vec<u64>> = numbers.map(|n| n.parse().ok()).collect();
    if numbers.is_none_or(|n| n.as_slice() <= &WITHOUT[..]) {
        return Err(format!("The newest release of lit, {tag}, has no queue of its own yet, so there is nothing for the workflow to run. Try again after the next one: https://github.com/{HOME}/releases").into());
    }
    let assets = found.field("assets")?.array()?;
    let sums = assets
        .iter()
        .find(|a| text(a, "name") == Some("SHA256SUMS"));
    let checksums = sums
        .and_then(|a| text(a, "digest")?.strip_prefix("sha256:"))
        .ok_or_else(|| failed(format!("{tag} has no list of checksums")))?
        .to_owned();
    let commit = client
        .get(&format!("repos/{HOME}/commits/{tag}"))
        .map_err(failed)?;
    Ok(Release {
        commit: commit.field("sha")?.string()?.to_owned(),
        checksums,
        tag,
    })
}

impl Plan {
    fn workflow(&self) -> String {
        let (branch, label, options) = (&self.branch, &self.label, &self.options);
        let quoted = |s: &str| {
            let mut out = String::new();
            crate::json::quote(s, &mut out);
            out
        };
        let single = |s: &str| s.replace('\'', "''");
        let tests = self.tests.iter().map(|w| w.name.clone());
        let watched = once(tests.clone().chain(self.also.iter().cloned()).collect());
        let watched: Vec<_> = watched.iter().map(|n| quoted(&literally(n))).collect();
        // For a pull request these jobs are skipped, and to GitHub a skipped job has passed. With
        // the name of a required check one would stand in for it.
        let mut taken = self.taken.clone();
        let mut free = |mut id: String| {
            while !taken.insert(id.to_lowercase()) {
                id.push('2');
            }
            id
        };
        let last = free("land".into());
        let mut jobs = String::new();
        let mut ids: Vec<String> = Vec::new();
        for w in &self.tests {
            let id = free(format!("lit-{}", stem(&w.file)));
            let rights = match w.permissions(self.writes).as_deref() {
                None => String::new(),
                Some([(all, level)]) if level.is_empty() => format!("    permissions: {all}\n"),
                Some(asked) => {
                    let rows = asked.iter().map(|(s, l)| format!("      {s}: {l}\n"));
                    format!("    permissions:\n{}", rows.collect::<String>())
                }
            };
            jobs += &format!("  {id}:\n    if: startsWith(github.ref, 'refs/heads/lit/flight/')\n    uses: ./{PLACE}/{}\n    secrets: inherit\n{rights}\n", w.file);
            ids.push(id);
        }
        let (others, over) = match self.outside.as_slice() {
            [] => (String::new(), ""),
            outside => (
                format!(
                    "  # {} from elsewhere.\n  status:\n  check_run:\n    types: [completed]\n",
                    match outside {
                        [one] => format!("`{one}` comes"),
                        several => format!("{} come", ticked(several)),
                    }
                ),
                "\n      && github.event.state != 'pending'",
            ),
        };
        let several = |checks: &[String]| match checks {
            [one] => quoted(one),
            several => {
                let rows = several.iter().map(|c| format!("\n            {c}"));
                format!("|{}", rows.collect::<String>())
            }
        };
        let context = several(&once(
            tests.map(|name| format!("workflow:{name}")).collect(),
        ));
        let mut extra = String::new();
        if !self.about.is_empty() {
            extra += &format!("          # Checks of a pull request that a batch goes without.\n          pr-checks: {}\n", several(&self.about));
        }
        if branch != "main" {
            extra += &format!("          branch: {}\n", quoted(branch));
        }
        if label != "lit-ready" {
            extra += &format!("          label: {}\n", quoted(label));
        }
        if !self.after.is_empty() {
            let files: Vec<_> = self.after.iter().map(|w| w.file.clone()).collect();
            extra += &format!(
                "          # GitHub does not start these by itself for what this token lands.\n          after: {}\n",
                several(&files)
            );
        }
        let runner = if self.private {
            "ubuntu-slim"
        } else {
            "ubuntu-latest"
        };
        // GitHub may keep to itself that a check from elsewhere is there.
        let clock = match self.private || self.outside.is_empty() {
            true => "41 * * * *",
            false => "11,26,41,56 * * * *",
        };
        let Release {
            tag,
            commit,
            checksums,
        } = &self.release;
        format!(
            "\
# Written by `lit init`. It gives this repository a merge queue: put the label `{label}` on a pull
# request, and lit tests it on top of {branch} together with the others that are ready and lands
# exactly what passed. https://github.com/{HOME}#land-pull-requests
#
# After you add or rename a workflow with tests, delete this file and run this again:
#   lit init{options}
name: lit

on:
  # lit starts this workflow itself, on the branch of a batch that has to be tested.
  workflow_dispatch:
  # The rest wakes lit up: the label, what becomes of a pull request that has it, a push, and a clock
  # for what no event tells. For most of these GitHub takes this file from the default branch.
  pull_request_target:
    types: [labeled, unlabeled, synchronize, edited, ready_for_review, converted_to_draft, closed]
  pull_request_review:
    types: [submitted]
  workflow_run:
    workflows: [{watched}]
    types: [completed]
  push:
    branches: [{pushed}]
{others}  schedule:
    - cron: \"{clock}\"

jobs:
  # What a batch has to pass: the same as a pull request. No code of a pull request runs elsewhere.
{jobs}  {last}:
    needs: [{ids}]
    if: >-
      always()
      && (!github.event.pull_request || github.event.label.name == '{wanted}'
      || contains(github.event.pull_request.labels.*.name, '{wanted}'))
      && (github.event.action != 'edited' || github.event.changes.base)
      && (github.event_name != 'pull_request_review' || (github.event.review.state == 'approved'
      && github.event.pull_request.head.repo.full_name == github.repository))
      && github.event.workflow_run.head_branch != '{own}'{over}
    runs-on: {runner}
    timeout-minutes: 10
    concurrency:
      group: lit-land
      queue: max
    permissions:
      actions: write
      checks: read
      contents: write
      issues: write
      pull-requests: write
      statuses: read
    steps:
      - {STEP}{commit} # {tag}
        with:
          version: {tag}
          checksums: {checksums}
          token: ${{{{ github.token }}}}
          queue: lit
          dispatch: {FILE}
          needs: ${{{{ join(needs.*.result, ' ') }}}}
          context: {context}
          land: {land}
{extra}",
            watched = watched.join(", "),
            pushed = quoted(branch),
            ids = ids.join(", "),
            wanted = single(label),
            own = single(branch),
            land = self.land.name(),
        )
    }
    fn report(
        &self,
        repository: &str,
        changed: &[(String, String)],
        notes: &[String],
        dry: Option<&String>,
    ) -> String {
        let (branch, label) = (&self.branch, &self.label);
        let tests = names(&self.tests);
        let mut said = match dry {
            Some(text) => format!(
                "This is what lit init would write for {repository}. Nothing was changed.\n\n--- {PLACE}/{FILE}\n{text}---\n"
            ),
            None => format!("lit is set up for {repository}. Wrote {PLACE}/{FILE}.\n"),
        };
        for (file, what) in changed {
            said += &format!("{PLACE}/{file}: {what}.\n");
        }
        if !notes.is_empty() {
            said += &format!("\nLook at this first:\n{}", bullets(notes));
        }
        let how = match self.land {
            Way::Squash => "squash merges",
            Way::Merge => "merge commits",
            Way::Push => "a push of the tested commit",
        };
        let approved = if self.reviews {
            " and they are approved"
        } else {
            ""
        };
        said += &format!(
            "\nHow it works: put the label `{label}` on a pull request, best right when you open it. While its own checks run, lit runs {tests} on top of {branch} for all that wait, together. Once both have passed{approved}, it lands them with {how}. One that fails gets a comment and the label `lit-returned`. Pull requests from forks, from branches called `lit/...`, and those that change a workflow file, are yours to merge by hand. lit looks when something happens to one, and once an hour for what GitHub starts no workflow for. Everyone who can set the label can have a pull request landed.\n"
        );
        if self.private {
            said += "\nPrivate repositories pay for Actions minutes. lit adds about four minutes of GitHub's smallest runner ($0.002 each) for a pull request, and one more run of its tests, which takes the place of the one on the branch after it lands. Its look every hour comes to about $1.50 a month. To save some of the runs and land later, add `stack-depth: 0` and `early-boarding: false` to the inputs of lit.\n";
        } else {
            said += &format!("\nWhen nothing happens in a public repository for 60 days, GitHub switches off its workflows that have a clock, and {FILE} is one. If lit does not answer after a long break, enable it again on the Actions page.\n");
        }
        let both = match &self.home {
            Some(home) => format!("{home} and into {branch}"),
            None => branch.clone(),
        };
        said += &format!(
            "\nNext: commit these files and merge them into {both} by hand, since lit only starts there. Its first run creates the label. If coding agents work here, tell them in AGENTS.md or CLAUDE.md:\n\n  Open pull requests into {branch} with the label `{label}` (gh pr create --label '{label}'). lit tests and lands them.\n  It leaves drafts alone, and those that still need an approval, until that changes.\n  If a check of its own fails, push a fix. lit waits for that and does not say so.\n  If it gets the label `lit-returned` or another comment by lit, read that and push a fix. lit then takes it again.\n  Do not name a branch `lit` or `lit/...`: lit passes over these.\n"
        );
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn read(file: &str, text: &str) -> Workflow {
        Workflow::read(file, text.to_owned())
    }
    fn said<T>(found: Result<T>) -> String {
        match found {
            Err(Stop::Cannot(why) | Stop::Usage(why)) => why,
            Ok(_) => panic!("it found something"),
        }
    }
    #[test]
    fn a_remote_names_its_repository() {
        for url in [
            "https://github.com/owner/repo.git",
            "https://user:secret@github.com/owner/repo",
            "git@github.com:owner/repo.git",
            "ssh://git@github.com/owner/repo/",
            "ssh://git@ssh.github.com:443/owner/repo.git",
        ] {
            assert_eq!(repository(url).as_deref(), Some("owner/repo"), "{url}");
        }
        for url in ["https://gitlab.com/owner/repo", "/srv/repo.git", "C:/repo"] {
            assert_eq!(repository(url), None, "{url}");
        }
    }
    #[test]
    fn it_lands_the_way_the_branch_always_did() {
        use Way::{Merge, Squash};
        let merges = "a b\tMerge pull request #3 from o/x\nc\tFix\nd e\tMerge pull request #2";
        let squashes = "a\tAdd x (#3)\nb\tAdd y (#2)\nc d\tMerge branch 'y'";
        assert_eq!(way(&[Merge, Squash], merges), Some(Merge));
        assert_eq!(way(&[Merge, Squash], squashes), Some(Squash));
        assert_eq!(way(&[Merge, Squash], ""), Some(Squash));
        assert_eq!(way(&[Squash], merges), Some(Squash));
        assert_eq!(way(&[Merge], squashes), Some(Merge));
        assert_eq!(way(&[], merges), None);
    }
    /// A workflow with one job that looks at the code, unless it is about a title.
    fn flow(name: &str, on: &str) -> Workflow {
        let step = match name {
            "title" => "some/title-check@v1",
            _ => "actions/checkout@v5",
        };
        let text =
            format!("name: {name}!\non: {on}\njobs: {{{name}: {{steps: [{{uses: {step}}}]}}}}\n");
        read(&format!("{name}.yml"), &text)
    }
    /// `sort` for main, with the workflows and the checks that are named.
    fn sorted(all: &[Workflow], tests: &[&str], about: &[&str], need: &[&str]) -> Result<Sorted> {
        let need = need.iter().map(|n| (n.to_string(), *n != "vercel"));
        let need: Vec<_> = need.collect();
        let given = " --label x".to_owned();
        let chosen = Chosen {
            tests,
            about,
            given,
        };
        sort(all, &chosen, &need, "main")
    }
    fn files(found: &[Workflow]) -> Vec<&str> {
        found.iter().map(|w| w.file.as_str()).collect()
    }
    #[test]
    fn it_asks_which_tests_count_unless_only_one_can() {
        let (ci, lint) = (flow("ci", "[pull_request]"), flow("lint", "push"));
        let title = flow("title", "pull_request");
        let deploy = flow("deploy", "{push: {branches: [main]}}");
        let few = [ci.clone(), deploy.clone(), title.clone()];
        let found = sorted(&few, &[], &[], &[]).ok().unwrap();
        assert_eq!(files(&found.tests), ["ci.yml"]);
        assert_eq!(files(&found.left), ["title.yml"]);
        let all = [ci, deploy.clone(), lint, title];
        let why = said(sorted(&all, &[], &[], &[]));
        assert!(
            why.contains("  ci.yml     ci!\n  lint.yml   lint!\n"),
            "{why}"
        );
        assert!(
            why.contains("title.yml  title! (about the pull request"),
            "{why}"
        );
        assert!(
            why.ends_with("lit init --label x --test ci.yml --test lint.yml"),
            "{why}"
        );
        assert!(!why.contains("deploy.yml"));
        let named = [".github/workflows/lint.yml", "ci.yml"];
        let found = sorted(&all, &named, &[], &[]).ok().unwrap();
        assert_eq!(files(&found.tests), ["lint.yml", "ci.yml"]);
        let none = said(sorted(&all, &["no.yml"], &[], &[]));
        assert!(none.contains("There is no workflow"));
        assert!(said(sorted(&[deploy], &[], &[], &[])).contains("No workflow"));

        // What the branch requires settles it, whoever else is named.
        let need = ["lint (3)", "title", "vercel"];
        let found = sorted(&all, &[], &[], &need).ok().unwrap();
        assert_eq!(files(&found.tests), ["lint.yml"]);
        assert_eq!(
            (found.about, found.also),
            (vec!["title".into()], vec!["title!".into()])
        );
        assert_eq!(found.outside, ["vercel"]);
        let found = sorted(&all, &["ci.yml"], &[], &need).ok().unwrap();
        assert_eq!(files(&found.tests), ["ci.yml", "lint.yml"]);
        // Unless a batch goes without it.
        let found = sorted(&all, &[], &["lint (3)", "vercel"], &need);
        assert!(said(found).contains("Say which of them"));
        let found = sorted(&all, &["ci.yml"], &["lint (3)", "vercel"], &need);
        let found = found.ok().unwrap();
        assert_eq!(files(&found.tests), ["ci.yml"]);
        assert_eq!(found.about, ["lint (3)", "title", "vercel"]);
        assert!(found.outside.is_empty());

        // A second one can stand in for the test where a filter keeps that from running, and lit hears
        // of it.
        let with = |name: &str, step: &str| {
            let on = "{pull_request: {paths: [docs/**]}}";
            let job = format!("test: {{steps: [{step}]}}");
            let text = format!("name: {name}!\non: {on}\njobs: {{{job}}}\n");
            read(&format!("{name}.yml"), &text)
        };
        let code = with("ci", "{uses: actions/checkout@v5}");
        let other = with("act", "{uses: acme/act@v1}");
        let says = with("skip", "{run: echo}");
        let title = with("title", "{uses: acme/check-title@v1}");
        for (all, tests, about, also) in [
            ([&code, &says], vec!["ci.yml"], vec![], vec!["skip!"]),
            ([&other, &says], vec!["act.yml"], vec![], vec!["skip!"]),
            ([&code, &other], vec!["ci.yml", "act.yml"], vec![], vec![]),
            (
                [&says, &title],
                vec!["skip.yml"],
                vec!["title.yml/test"],
                vec!["title!"],
            ),
        ] {
            let all = all.map(Clone::clone);
            let found = sorted(&all, &[], &[], &["test"]).ok().unwrap();
            assert_eq!(files(&found.tests), tests);
            assert_eq!(
                (found.about, found.also),
                (
                    about.into_iter().map(String::from).collect(),
                    also.into_iter().map(String::from).collect()
                )
            );
        }

        // One that runs as the branch has it reports on pull requests too.
        let on = |name| flow(name, "pull_request_target");
        let all = [on("title"), flow("ci", "pull_request")];
        let found = sorted(&all, &[], &[], &["ci", "title"]).ok().unwrap();
        assert_eq!(files(&found.tests), ["ci.yml"]);
        assert_eq!(
            (found.about, found.also),
            (vec!["title".into()], vec!["title!".into()])
        );
        assert!(found.outside.is_empty());
    }
    #[test]
    fn workflows_of_one_name_count_together() {
        let named = |file: &str, on: &str, job: &str| {
            let step = "steps: [{uses: actions/checkout@v5}]";
            read(
                file,
                &format!("name: CI\non: {on}\njobs: {{{job}: {{{step}}}}}\n"),
            )
        };
        let all = [
            named("back.yml", "pull_request", "back"),
            named("front.yml", "pull_request", "front"),
            named("night.yml", "schedule", "night"),
        ];
        let found = sorted(&all, &["back.yml"], &[], &[]).ok().unwrap();
        assert_eq!(files(&found.tests), ["back.yml", "front.yml"]);
        assert_eq!(files(&found.twins), ["front.yml"]);
        let found = sorted(&all, &["back.yml", "front.yml"], &[], &[]);
        assert!(found.ok().unwrap().twins.is_empty());
        // One that a batch cannot call would leave it short.
        let guard = named("guard.yml", "pull_request_target", "guard");
        let all = [all[0].clone(), guard];
        let why = said(sorted(&all, &[], &[], &[]));
        assert!(
            why.contains("guard.yml is called `CI` like one of the tests"),
            "{why}"
        );
        // Of two that report one check, the one that looks at the code is the test.
        let other = "on: pull_request\njobs: {back: {steps: [{run: exit 0}]}}\n";
        let all = [read("a.yml", other), all[0].clone()];
        let found = sorted(&all, &[], &[], &["back"]).ok().unwrap();
        assert_eq!(files(&found.tests), ["back.yml"]);
        assert!(found.about.is_empty() && found.outside.is_empty());
    }
    #[test]
    fn a_job_that_a_batch_cannot_have_is_settled_beforehand() {
        let ci = |job: &str| {
            let check = "steps: [{uses: actions/checkout@v5}]";
            let text = format!("on: pull_request\njobs:\n  test: {{{check}}}\n  {job}\n");
            [read("ci.yml", &text.replace("CODE", check))]
        };
        let sizes = "sizes: {if: github.event_name == 'pull_request', CODE}";
        let found = sorted(&ci(sizes), &[], &[], &["test"]).ok().unwrap();
        assert_eq!(found.about, ["sizes"]);
        assert_eq!(found.skipped, BTreeMap::from([("sizes".into(), false)]));
        assert!(found.blocked.is_empty());
        // Whoever requires it has to say so.
        let found = sorted(&ci(sizes), &[], &[], &["test", "sizes"])
            .ok()
            .unwrap();
        let [why] = found.blocked.as_slice() else {
            panic!("{:?}", found.blocked)
        };
        assert!(why.contains("run lit init with --pr-check sizes."), "{why}");
        let found = sorted(&ci(sizes), &[], &["sizes"], &["test", "sizes"]);
        let found = found.ok().unwrap();
        assert_eq!((found.about, found.blocked), (vec!["sizes".into()], vec![]));
        // The branch asks for it by its name alone.
        let of_one = sorted(&ci(sizes), &[], &["ci.yml/sizes"], &["test", "sizes"]);
        let why = said(of_one);
        assert!(
            why.contains("run lit init with --pr-check sizes: neither"),
            "{why}"
        );
        // What its matrix makes of its name only shows then.
        let odd = "sizes: {name: \"on ${{ matrix.os }}\", if: \"!!github.head_ref\", CODE}";
        let found = sorted(&ci(odd), &[], &[], &[]).ok().unwrap();
        assert_eq!((found.about, found.blocked), (vec!["on *".into()], vec![]));
        let found = sorted(&ci(odd), &[], &[], &["on linux"]).ok().unwrap();
        let both = "run lit init with --pr-check \"on linux\" --pr-check \"on *\".";
        assert!(found.blocked[0].ends_with(both), "{:?}", found.blocked);
        let found = sorted(&ci(odd), &[], &["on linux", "on *"], &["on linux"]);
        assert!(found.ok().unwrap().blocked.is_empty());
        // A `*` alone lifts nothing that the branch requires.
        let why = said(sorted(&ci(odd), &[], &["on *"], &["on linux"]));
        assert!(why.contains("--pr-check \"on linux\": neither"), "{why}");
        // Where another job of that name runs for a batch, nothing is missing.
        let two = "again: {name: test, if: github.head_ref != '', CODE}";
        let found = sorted(&ci(two), &[], &[], &["test"]).ok().unwrap();
        assert!(found.about.is_empty() && found.blocked.is_empty());
    }
    #[test]
    fn going_without_a_test_is_for_somebody_to_decide() {
        let ci = |on: &str, jobs: &[&str]| {
            let check = "steps: [{uses: actions/checkout@v5}]";
            let jobs: String = jobs.iter().map(|job| format!("  {job}\n")).collect();
            let text = format!("on: {on}\njobs:\n  lint: {{CODE}}\n{jobs}");
            [read("ci.yml", &text.replace("CODE", check))]
        };
        let sort = |ci: &[Workflow], about: &[&str]| sorted(ci, &[], about, &[]).ok().unwrap();
        // The usual way to test each push once, and those from forks as well.
        let once = "test: {if: \"github.event_name == 'push' || github.event.pull_request.head.repo.fork\", CODE}";
        let both = "[push, pull_request]";
        let found = sort(&ci(both, &[once]), &[]);
        let why = &found.blocked[0];
        assert!(
            why.contains("The job `test` in ci.yml runs for pull requests and for pushes, and"),
            "{why}"
        );
        assert!(why.ends_with("run lit init with --pr-check test."), "{why}");
        let found = sort(&ci(both, &[once]), &["test"]);
        assert_eq!((found.about, found.blocked), (vec!["test".into()], vec![]));
        // GitHub's queue goes without that one too, most pull requests without the next ones, and the
        // last ones put something out.
        let queue = "[push, pull_request, merge_group]";
        let main = "{push: {branches: [main]}, pull_request: {}}";
        let some = |of: &str| format!("a: {{if: \"github.event_name == 'push' || {of}\", CODE}}");
        let each = "github.event_name == 'pull_request'";
        for (on, job) in [
            (queue, once.replace("test:", "a:")),
            (
                main,
                some("contains(github.event.pull_request.labels.*.name, 'slow')"),
            ),
            (main, some("startsWith(github.head_ref, 'release-')")),
            (
                main,
                some(each).replace("CODE", "env: {A: npx pkg-pr-new publish}, CODE"),
            ),
        ] {
            let found = sort(&ci(on, &[&job]), &[]);
            assert_eq!(
                (found.about, found.blocked),
                (vec!["a".into()], vec![]),
                "{job}"
            );
        }
        // The push to its own branch runs that for each of them.
        let label = some("contains(github.event.pull_request.labels.*.name, 'slow')");
        assert_eq!(sort(&ci(both, &[&label]), &[]).blocked.len(), 1);
        assert_eq!(sort(&ci(main, &[&some(each)]), &[]).blocked.len(), 1);
        // One that needs an environment can be a test all the same.
        let live = some(each).replace("CODE", "environment: live, CODE");
        assert_eq!(sort(&ci(main, &[&live]), &[]).blocked.len(), 1);
        let queued = "if: \"github.event_name != 'workflow_dispatch'\", CODE}";
        let two = [format!("\"a (b)\": {{{queued}"), format!("c: {{{queued}")];
        let found = sort(&ci(queue, &[&two[0], &two[1]]), &[]);
        let why = &found.blocked[0];
        assert!(why.starts_with("The jobs `a (b)`, `c` in ci.yml run for pull requests and in GitHub's merge queue, and"), "{why}");
        assert!(
            why.ends_with("with --pr-check \"a (b)\" --pr-check c."),
            "{why}"
        );
    }
    #[test]
    fn what_a_push_to_the_branch_did_is_started_or_told() {
        let said = |all: &[Workflow], tests: &[Workflow], named: &[&str], private| {
            let mut notes = Vec::new();
            let found = after(all, tests, named, "main", private, &mut notes);
            let found = found.ok().unwrap();
            let files: Vec<_> = found.iter().map(|w| w.file.clone()).collect();
            notes.extend(found.iter().filter_map(|w| landed(w, "main")));
            (files.join(" "), notes.join("\n"))
        };
        let ci = flow("ci", "[push, pull_request]");
        let ships = "on: [push, pull_request]\njobs: {test: {}, ship: {environment: live, steps: [{if: github.event_name == 'push'}]}}\n";
        let ships = [read("ci.yml", ships)];
        let deploy =
            "on: {workflow_run: {workflows: [ci!], branches: [main], types: [completed]}}\n";
        let deploy = read("deploy.yml", deploy);
        let release = "on:\n  push:\n    branches: ['releases/v[0-9]+']\n";
        let release = read("release.yml", release);

        let tests = [ci.clone()];
        let (files, notes) = said(&[ci.clone(), release], &tests, &[], false);
        assert_eq!((files.as_str(), notes.as_str()), ("ci.yml", ""));
        let (files, notes) = said(&tests, &tests, &[], true);
        assert!(files.is_empty() && notes.contains("ci.yml will not run again on main"));
        // One that deploys has to run there in a private repository too.
        let (files, notes) = said(&ships, &ships, &[], true);
        assert!(files == "ci.yml" && !notes.contains("will not run again"));
        // What waits for the end of a run hears of none that lit started.
        let all = [ci.clone(), deploy];
        let (files, notes) = said(&all, &tests, &[], false);
        assert_eq!(files, "ci.yml");
        assert!(notes.contains("deploy.yml starts when ci.yml has run on main"));
        // One that is named comes on top.
        let (files, notes) = said(&all, &tests, &["deploy.yml"], false);
        assert_eq!((files.as_str(), notes.as_str()), ("ci.yml deploy.yml", ""));
        let asks = "on: {push: {}, workflow_dispatch: {inputs: {ring: {required: true}}}}\n";
        let asks = [read("ask.yml", asks)];
        let (files, notes) = said(&asks, &tests, &[], false);
        assert!(files.is_empty() && notes.contains("because it asks for an input"));
        let mut notes = Vec::new();
        assert!(after(&asks, &tests, &["ask.yml"], "main", false, &mut notes).is_err());
        let coverage = "on: {workflow_run: {workflows: ['*']}}\njobs: {a: {if: github.event.workflow_run.event == 'pull_request'}}\n";
        let all = [ci, read("coverage.yml", coverage)];
        assert_eq!(said(&all, &tests, &[], false).1, "");
        // What would do something else when it is started by hand is not lit's to start.
        let ship = "on: {push: {branches: [main]}, workflow_dispatch: {inputs: {ring: {default: lab}}}}\njobs:\n  a:\n    run: ship ${{ inputs.ring || 'live' }}\n";
        let ship = [read("ship.yml", ship)];
        let (files, notes) = said(&ship, &tests, &[], false);
        assert!(files.is_empty());
        assert!(
            notes.contains("GitHub then fills in `ring: lab`. Name it"),
            "{notes}"
        );
        let (files, notes) = said(&ship, &tests, &["ship.yml"], false);
        assert!(files == "ship.yml" && notes.contains("line 4: run: ship ${{ inputs.ring"));
        assert!(notes.contains("its inputs are what they are by default. Check"));
        let hand = "on: [push, workflow_dispatch]\njobs:\n  lab: {}\n  live: {if: github.event_name == 'workflow_dispatch'}\n";
        let hand = [read("ship.yml", hand)];
        let (files, notes) = said(&hand, &tests, &[], false);
        assert!(files.is_empty() && notes.contains("that also runs `live`. Name it"));
        assert_eq!(
            said(&hand, &tests, &["ship.yml"], false).0.as_str(),
            "ship.yml"
        );
        // Those that wait for certain files are named together.
        let docs = |name: &str| flow(name, "{push: {paths: [docs]}}");
        let (files, notes) = said(&[docs("a"), docs("b")], &tests, &[], false);
        assert!(files.is_empty() && notes.starts_with("a.yml and b.yml run for pushes to main"));
        // A job that only a push starts would never run again. What is the same either way is not told.
        let push = "github.event_name == 'push' && github.ref == 'refs/heads/main'";
        let ship = format!("on: [push, pull_request]\njobs:\n  test:\n    if: github.event_name != 'schedule'\n  ship:\n    if: {push}\n");
        let ship = [read("ci.yml", &ship)];
        let (files, notes) = said(&ship, &ship, &[], true);
        assert_eq!(files, "ci.yml");
        assert!(
            notes.contains("not `push`. `ship` is skipped then. Let it run"),
            "{notes}"
        );
        assert!(
            notes.contains("line 6: ") && !notes.contains("line 4: "),
            "{notes}"
        );
    }
    #[test]
    fn the_tests_of_a_batch_do_not_cancel_each_other() {
        let test = |file: &str, group: &str| {
            read(
                file,
                &format!("on: pull_request\nconcurrency:\n  group: {group}\njobs: {{}}\n"),
            )
        };
        let told = |tests: &mut [Workflow]| {
            let mut notes = Vec::new();
            let (changed, blocked) = apart(tests, &mut notes);
            let changed: Vec<_> = changed.into_iter().map(|(file, _)| file).collect();
            (changed.join(" "), blocked.join("\n") + &notes.join("\n"))
        };
        // The group that GitHub's own pages recommend, in both.
        let usual = "${{ github.workflow }}-${{ github.ref }}";
        let other = "${{ github.workflow }}-${{ github.head_ref || github.ref }}";
        let mut tests = [test("ci.yml", usual), test("lint it.yml", other)];
        assert_eq!(told(&mut tests), ("ci.yml lint it.yml".into(), "".into()));
        assert!(tests[0].text.contains(&format!("group: ci-{usual}\n")));
        assert!(tests[1].text.contains(&format!("group: lint-it-{other}\n")));
        // One by itself stays as it is, and so do two that differ.
        let mut one = [test("ci.yml", usual)];
        assert_eq!(told(&mut one), ("".into(), "".into()));
        let mut two = [
            test("ci.yml", usual),
            test("lint.yml", "lint-${{ github.ref }}"),
        ];
        assert_eq!(told(&mut two), ("".into(), "".into()));
        // What lit cannot change it says, and what keeps every batch from passing stops it.
        let flow = |file: &str, lines: &str| {
            let text = format!("on: pull_request\nconcurrency:\n  group: {lines}\njobs: {{}}\n");
            read(file, &text)
        };
        let group = |lines: &str| flow("a.yml", lines);
        let finds = |tests: &[Workflow]| {
            let mut notes = Vec::new();
            let (_, blocked) = apart(&mut tests.to_vec(), &mut notes);
            (blocked, notes)
        };
        let stop = "\n  cancel-in-progress: true";
        let own = "x-${{ github.ref }}";
        for (tests, blocks, why) in [
            (vec![own.to_owned() + stop, own.into()], true, "share the concurrency group `x-${{ github.ref }}` of a.yml, and stop each other. Use `a-${{ github.ref }}` instead."),
            (vec![own.into(), own.into()], false, "and run one after the other."),
            (vec![own.into(), own.into(), own.into()], true, "and stop each other."),
            (vec!["lab".to_owned() + stop], true, "All batches would share the concurrency group `lab` of a.yml, and each would stop the one before."),
            (vec!["lab".into()], false, "GitHub keeps only the newest."),
        ] {
            let tests = ["a.yml", "b.yml", "c.yml"].iter().zip(&tests);
            let tests: Vec<_> = tests.map(|(file, lines)| flow(file, lines)).collect();
            let (blocked, notes) = finds(&tests);
            let told = if blocks { &blocked } else { &notes };
            assert!(told[0].contains(why), "{told:?}");
            assert!(blocked.is_empty() != blocks && notes.is_empty() == blocks);
        }
        assert_eq!(finds(&[group("lab\n  queue: max")]), (vec![], vec![]));
        // One that two of the tests call: no name of its own can keep these apart.
        let called = usual.to_owned() + stop;
        let (blocked, _) = finds(&[group(&called), group(&called)]);
        assert!(blocked[0].contains("Several of them call it, so give each of those a group"));
        let called = "${{ inputs.os }}-${{ github.ref }}".to_owned() + stop;
        let (blocked, notes) = finds(&[group(&called), group(&called)]);
        assert!(blocked.is_empty() && notes[0].contains("and stop each other"));
        // What only a pull request has gives way to the branch.
        let mut pull = [group("ci-${{ github.head_ref }}")];
        assert_eq!(told(&mut pull), ("a.yml".into(), "".into()));
        assert!(pull[0]
            .text
            .contains("ci-${{ github.head_ref || github.ref }}"));
        // A deployment in there never runs for a batch, and another may not.
        let ship = |when: &str| {
            let job = format!(
                "ship: {{concurrency: {{group: live, cancel-in-progress: true}}, if: {when}}}"
            );
            finds(&[read(
                "a.yml",
                &format!("on: pull_request\njobs:\n  {job}\n"),
            )])
        };
        assert_eq!(ship("github.ref == 'refs/heads/main'"), (vec![], vec![]));
        let (blocked, notes) = ship("needs.a.outputs.b");
        assert!(blocked.is_empty() && notes[0].contains("each would stop the one before"));
        assert_eq!(ship("github.event_name").0.len(), 1);
    }
    #[test]
    fn it_points_at_what_a_batch_would_do_differently() {
        let ci = read(
            "ci.yml",
            "on: pull_request\nconcurrency:\n  group: ci-${{ github.event.pull_request.number }}\njobs:\n  a:\n    steps:\n      # github.event_name\n      - if: github.event_name != 'pull_request'\n      - if: \"!github.event.pull_request.draft && github.event_name != 'merge_group'\"\n      - run: echo $GITHUB_EVENT_NAME\n      - if: github.event_name == 'schedule'\n",
        );
        let found = doubts(std::slice::from_ref(&ci), "main").join("\n");
        assert!(found.contains("line 8: - if: github.event_name != 'pull_request'"));
        assert!(found.contains("line 10: "));
        // A comment, its concurrency group, and what is the same either way.
        assert!(
            !["line 3", "line 7", "line 9", "line 11"]
                .iter()
                .any(|line| found.contains(line)),
            "{found}"
        );
        let fine =
            "on: pull_request\nconcurrency: ${{ github.head_ref || github.ref }}\njobs: {}\n";
        assert!(doubts(&[read("ci.yml", fine)], "main").is_empty());
        let more = read("ci.yml", "on: {pull_request: {paths: [src]}, workflow_call: {inputs: {os: {required: true}}}}\njobs: {a: {run: \"nx affected ${{ inputs.os }}\"}}\n");
        let more = doubts(&[more], "trunk").join("\n");
        assert!(
            more.contains("asks for inputs") && more.contains("no such filter"),
            "{more}"
        );
        assert!(
            more.contains("since `origin/trunk`") && more.contains("line 2: "),
            "{more}"
        );
        assert!(more.contains("lit gives ci.yml no inputs"), "{more}");
        // Several of them are told together, each line with its file.
        let mut lint = ci.clone();
        lint.file = "lint.yml".into();
        let found = doubts(&[ci, lint], "main");
        assert!(found[0].starts_with("For a batch, ci.yml and lint.yml run with the event"));
        for line in ["\n    ci.yml, line 8: - if", "\n    lint.yml, line 8: - if"] {
            assert!(found[0].contains(line), "{found:?}");
        }
    }
    #[test]
    fn it_points_at_who_a_batch_is_and_at_what_it_cannot_tell() {
        let live = "on: pull_request\njobs:\n  a: {environment: lab, steps: [{uses: actions/checkout@v5}]}\n  b: {steps: [{run: ./ask}]}\n";
        let found = doubts(&[read("ci.yml", live)], "main");
        let [unsaid, sign] = found.as_slice() else {
            panic!("{found:?}")
        };
        assert!(unsaid.starts_with("lit cannot tell whether `b` in ci.yml tests the code"));
        assert!(unsaid.ends_with("run lit init with --pr-check b."));
        assert!(sign.starts_with("`a` in ci.yml uses an environment, or asks GitHub"));
        assert!(sign.contains("has to allow `lit/flight/main/*` too"));
        let two = [read("ci.yml", live), read("e2e.yml", live)];
        let found = doubts(&two, "main").join("\n");
        assert!(found.contains("`a` in ci.yml, `a` in e2e.yml use an environment, or ask GitHub"));
        // Steps and jobs that only GitHub's queue ran.
        let queue = "on: [pull_request, merge_group]\njobs:\n  a:\n    steps:\n      - if: github.event_name == 'merge_group'\n";
        let found = doubts(&[read("ci.yml", queue)], "main").join("\n");
        assert!(found.contains("line 5: - if: github.event_name == 'merge_group'"));
    }
    /// What `sort` finds in the way and what it says for one workflow with these jobs. CODE is a step
    /// that fetches the code.
    fn told(jobs: &str, about: &[&str], need: &[&str]) -> (Vec<String>, String, String) {
        let check = "steps: [{uses: actions/checkout@v5}]";
        let text = format!("on: [pull_request, merge_group]\njobs:\n  test: {{{check}}}\n{jobs}");
        let ci = read("ci.yml", &text.replace("CODE", check));
        let found = sorted(&[ci], &[], about, need).ok().unwrap();
        (
            found.about,
            found.blocked.join("\n"),
            found.notes.join("\n"),
        )
    }
    const GATE: &str = "  all: {needs: [test, more], if: always(), steps: [{run: ./look}]}\n";
    #[test]
    fn a_job_that_another_waits_for_counts_like_that_one() {
        let more = "  more: {if: github.event_name == 'pull_request', CODE}\n";
        let jobs = more.to_owned() + GATE;
        let (_, blocked, _) = told(&jobs, &[], &["all"]);
        assert!(
            blocked.starts_with("main requires `all`, which waits for `more`, and by an `if:` in ci.yml that job runs for pull requests and not for a batch."),
            "{blocked}"
        );
        assert!(blocked.ends_with("run lit init with --pr-check more."));
        // Where nothing is required, or a batch may go without, it has to be seen to.
        for (named, need) in [(&[][..], "test"), (&["more"], "all")] {
            let (about, blocked, notes) = told(&jobs, named, &[need]);
            assert_eq!((about, blocked), (vec!["more".to_owned()], "".to_owned()));
            assert_eq!(notes, "`all` in ci.yml waits for `more`, and a batch goes without it. See that it passes with a job that is skipped, or no batch does.");
        }
    }
    #[test]
    fn what_only_githubs_queue_ran_is_not_lost() {
        let more = "  more: {if: github.event_name == 'merge_group', CODE}\n";
        let (_, blocked, _) = told(more, &[], &["test", "more"]);
        assert!(
            blocked.starts_with("main requires `more`, and that job only runs for GitHub's merge queue, by an `if:` in ci.yml, so nothing would run it any more."),
            "{blocked}"
        );
        let jobs = more.to_owned() + GATE;
        assert!(told(&jobs, &[], &["all"])
            .1
            .contains("which waits for `more`, and that job only"));
        let (about, blocked, notes) = told(more, &[], &["test"]);
        assert!(about.is_empty() && blocked.is_empty());
        assert!(
            notes.starts_with("`more` only runs for GitHub's merge queue"),
            "{notes}"
        );
        let (_, blocked, notes) = told(more, &["more"], &["test", "more"]);
        assert_eq!((blocked, notes), ("".to_owned(), "".to_owned()));
        // A workflow of its own shows up nowhere else.
        let all = [flow("ci", "pull_request"), flow("slow", "merge_group")];
        let found = sorted(&all, &[], &[], &["ci"]).ok().unwrap();
        assert!(found.notes[0].starts_with("slow.yml only runs for GitHub's merge queue"));
        let found = sorted(&all, &["slow.yml"], &[], &["ci"]).ok().unwrap();
        assert_eq!(files(&found.tests), ["slow.yml", "ci.yml"]);
        assert!(found.notes.is_empty());
    }
    #[test]
    fn a_check_of_the_pull_request_that_a_batch_would_run_is_let_go() {
        let title = "  more: {steps: [{uses: some/title@v1}]}\n";
        let (about, blocked, notes) = told(title, &[], &["test"]);
        assert_eq!(
            (about, blocked, notes),
            (vec!["more".to_owned()], "".into(), "".into())
        );
        // One that waits for it would fail with it, or be skipped.
        let (about, _, notes) = told(&(title.to_owned() + GATE), &[], &["all"]);
        assert_eq!(about, ["more"]);
        assert!(
            notes.ends_with(
                "and see that a batch passes with that job skipped: `all` waits for it."
            ),
            "{notes}"
        );
        let (about, _, notes) = told(&format!("{title}  e2e: {{needs: more, CODE}}\n"), &[], &[]);
        assert!(about.is_empty());
        assert!(
            notes
                .ends_with("`e2e` waits for it. See that it passes without one and lets them run."),
            "{notes}"
        );
    }
    #[test]
    fn a_batch_has_to_test_something_and_mean_it() {
        // By that condition the tests of a pull request run for the push to its branch.
        let own = "github.event_name == 'push' || github.event.pull_request.head.repo.fork";
        let ci = format!("on: [push, pull_request]\njobs: {{test: {{if: {own}, steps: [{{uses: actions/checkout@v5}}]}}}}\n");
        for about in [&[][..], &["test"]] {
            let found = sorted(&[read("ci.yml", &ci)], &[], about, &[]);
            let blocked = found.ok().unwrap().blocked;
            assert!(
                blocked[0].starts_with(
                    "By their `if:`, the jobs of ci.yml that test the code do not run for a batch"
                ),
                "{blocked:?}"
            );
        }
        // Where there are others, one of them may be meant.
        let title = flow("title", "pull_request");
        let why = said(sorted(&[read("ci.yml", &ci), title], &[], &[], &[]));
        assert!(
            why.contains("none of them would test a batch. If one does, name it with --test."),
            "{why}"
        );
        let ask = "on: pull_request\njobs: {ask: {steps: [{run: ./ask}]}}\n";
        let why = said(sorted(
            &[read("ci.yml", &ci), read("ask.yml", ask)],
            &[],
            &[],
            &[],
        ));
        assert!(why.ends_with("lit init --label x --test ask.yml"), "{why}");
        // It is not proposed either.
        let all = [
            read("own.yml", &ci),
            flow("ci", "pull_request"),
            flow("lint", "pull_request"),
        ];
        let why = said(sorted(&all, &[], &[], &[]));
        assert!(
            why.contains("own.yml (runs for pull requests alone, by an `if:`)\n"),
            "{why}"
        );
        assert!(why.ends_with(" --test ci.yml --test lint.yml"), "{why}");
        // What may fail for a batch alone would land.
        for (when, sure) in [
            ("github.event_name != 'pull_request'", true),
            ("vars.X", false),
        ] {
            let more = format!("  more: {{continue-on-error: \"${{{{ {when} }}}}\", CODE}}\n");
            let (_, blocked, notes) = told(&more, &[], &["test"]);
            assert_eq!(
                blocked.starts_with("`more` in ci.yml has a `continue-on-error:` that holds"),
                sure
            );
            assert!(notes.is_empty(), "{notes}");
            assert_eq!(told(&more, &["more"], &["test"]).1, "");
        }
        let always = "  more: {continue-on-error: true, CODE}\n";
        assert_eq!(told(always, &[], &["test"]).1, "");
    }
    #[test]
    fn one_name_stands_for_one_job() {
        let job = |name: &str, how: &str| {
            let text = format!("name: {name}\non: pull_request\njobs: {{{name}: {{steps: [{{uses: actions/checkout@v5}}]}}, build: {{{how}}}}}\n");
            read(&format!("{name}.yml"), &text)
        };
        let code = "steps: [{uses: actions/checkout@v5}]";
        let pull = format!("if: github.event_name == 'pull_request', {code}");
        let title = "steps: [{uses: some/title@v1}]";
        for how in [&pull, title] {
            let all = [job("a", how), job("b", code)];
            for (tests, said) in [
                (&["a.yml", "b.yml"][..], "a.yml/build"),
                (&["a.yml"], "build"),
            ] {
                let found = sorted(&all, tests, &[], &[]).ok().unwrap();
                assert_eq!(
                    (found.about, found.blocked, found.notes),
                    (vec![said.to_owned()], vec![], vec![])
                );
            }
            // Whoever names it is told what else that is.
            let named = sorted(&all, &["a.yml", "b.yml"], &["build"], &[]);
            let named = named.ok().unwrap();
            assert!(named.blocked.is_empty(), "{:?}", named.blocked);
            assert!(
                named.notes[0].starts_with("With `build` in `pr-checks` lit lands a batch whatever a job of that name in b.yml says"),
                "{:?}",
                named.notes
            );
        }
        // Its name stands for all that a matrix makes of one, in the same workflow too.
        let more = "  more: {if: github.event_name == 'pull_request', CODE}\n  each: {name: 'more (${{ matrix.os }})', CODE}\n";
        let (about, blocked, _) = told(more, &[], &["test"]);
        assert!(about.is_empty(), "{about:?}");
        assert!(
            blocked.contains("by an `if:`, and to lit `more (${{ matrix.os }})` goes by the same name, and a batch has to pass that."),
            "{blocked}"
        );
        let way_out =
            "Or if a batch may go without both, run lit init with --pr-check ci.yml/more.";
        assert!(blocked.ends_with(way_out), "{blocked}");
        let more = more.replace("if: github.event_name == 'pull_request', CODE", title);
        let (about, blocked, _) = told(&more, &[], &["test"]);
        assert!(about.is_empty(), "{about:?}");
        assert!(
            blocked.contains("give it another `name:`, since to lit `more (${{ matrix.os }})` goes by the same name"),
            "{blocked}"
        );
        assert!(blocked.ends_with(way_out), "{blocked}");
        // Whoever goes without both is told so.
        let (about, blocked, notes) = told(&more, &["ci.yml/more"], &["test"]);
        assert_eq!(
            (about, blocked),
            (vec!["ci.yml/more".to_owned()], "".to_owned())
        );
        assert!(
            notes.starts_with("With `ci.yml/more` in `pr-checks` lit lands a batch whatever"),
            "{notes}"
        );
    }
    #[test]
    fn one_of_two_that_a_branch_requires_can_be_left_out() {
        let job = |file: &str, how: &str| {
            let text = format!("name: {file}\non: pull_request\njobs: {{lint: {{{how}steps: [{{uses: actions/checkout@v5}}]}}, {}: {{steps: [{{run: ./look}}]}}}}\n", &file[..1]);
            read(file, &text)
        };
        let all = [
            job("a.yml", "if: github.event_name == 'pull_request', "),
            job("b.yml", ""),
        ];
        let tests = &["a.yml", "b.yml"];
        let found = sorted(&all, tests, &[], &["lint"]).ok().unwrap();
        assert!(
            found.blocked[0].ends_with("run lit init with --pr-check a.yml/lint."),
            "{:?}",
            found.blocked
        );
        let found = sorted(&all, tests, &["a.yml/lint"], &["lint"]);
        let found = found.ok().unwrap();
        assert_eq!(
            (found.about, found.blocked, found.outside),
            (vec!["a.yml/lint".to_owned()], vec![], vec![])
        );
        // Without both nothing reports it any more.
        let both = &["a.yml/lint", "b.yml/lint"];
        let why = said(sorted(&all, tests, both, &["lint"]));
        assert!(
            why.contains("with --pr-check lint: neither a file"),
            "{why}"
        );
    }
    #[test]
    fn a_job_that_others_hang_on_has_to_run() {
        let plan = "  plan: {if: github.event_name == 'pull_request', CODE}\n  tell: {needs: plan, steps: [{run: ./tell}]}\n";
        let jobs = |names: &[&str]| -> String {
            let one = |name: &&str| {
                format!("  {name}: {{needs: plan, if: always() && needs.plan.outputs.go == 'true', CODE}}\n")
            };
            plan.to_owned() + &names.iter().map(one).collect::<String>()
        };
        let (about, blocked, _) = told(&jobs(&["back"]), &[], &["test", "back"]);
        assert!(about.is_empty(), "{about:?}");
        assert_eq!(blocked, "The job `plan` in ci.yml runs for pull requests and not for a batch, by an `if:`, and without it `back` does nothing there. Let it run where `github.event_name == 'workflow_dispatch'` too. Or if a batch may go without all of these, run lit init with --pr-check plan.");
        let many = ["a", "b", "c", "d", "e"];
        let (_, blocked, _) = told(&jobs(&many), &[], &["test"]);
        assert!(
            blocked.contains("without it `a`, `b`, `c` and 2 more do nothing there."),
            "{blocked}"
        );
        // Whoever goes without it is told what else that takes.
        let (about, blocked, _) = told(&jobs(&many[..2]), &["plan"], &["test"]);
        assert_eq!(
            (about, blocked),
            (
                ["a", "b", "plan", "tell"].map(str::to_owned).to_vec(),
                "".to_owned()
            )
        );
        // Where none of these tests anything, all of them go.
        let (about, blocked, _) = told(plan, &[], &["test"]);
        assert_eq!(
            (about, blocked),
            (vec!["plan".to_owned(), "tell".into()], "".to_owned())
        );
    }
    #[test]
    fn what_cannot_be_in_one_run_stops_it() {
        let test = |file: &str, step: &str| {
            let text = format!("on: pull_request\njobs: {{a: {{steps: [{{uses: actions/checkout@v5}}, {step}]}}}}\n");
            read(file, &text)
        };
        let seen = |tests: &[Workflow]| {
            let mut notes = Vec::new();
            (
                clashes(tests, "main", &mut notes).join("\n"),
                notes.join("\n"),
            )
        };
        let upload =
            |name: &str| format!("{{uses: actions/upload-artifact@v6, with: {{name: {name}}}}}");
        let of = |a: &str, b: &str| seen(&[test("a.yml", &upload(a)), test("b.yml", &upload(b))]);
        let (blocked, notes) = of("dist", "dist");
        assert!(
            blocked.starts_with("`a.yml`, `b.yml` each upload an artifact called `dist`."),
            "{blocked}"
        );
        assert!(notes.is_empty());
        assert_eq!(of("dist", "page"), ("".into(), "".into()));
        let sometimes = upload("dist").replace("{uses", "{if: failure(), uses");
        let (blocked, notes) = seen(&[test("a.yml", &upload("dist")), test("b.yml", &sometimes)]);
        assert!(blocked.is_empty(), "{blocked}");
        assert!(notes.is_empty() || notes.contains("`dist`"));
        // Without the code Git cannot tell what changed.
        let blind = "on: pull_request\njobs: {plan: {steps: [{uses: dorny/paths-filter@v3}]}}\n";
        let (blocked, _) = seen(&[read("ci.yml", blind)]);
        assert!(
            blocked.starts_with("`plan` in ci.yml finds out what changed without the code"),
            "{blocked}"
        );
        let many: Vec<_> = (0..51).map(|n| test(&format!("{n}.yml"), "{}")).collect();
        assert!(seen(&many).0.starts_with("A batch would run 51 workflows"));
        assert_eq!(seen(&many[1..]).0, "");
    }
}
