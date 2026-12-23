//! What lit reads of a GitHub Actions workflow, and the few changes `lit init` makes to one. It knows
//! the part of YAML that workflows are written in and keeps the rest as text.
pub mod expression;
use expression::{comes_to, holds, in_batch, minds, more_for, own_group, Event, Inputs};
use std::collections::{BTreeMap, BTreeSet};

/// Where GitHub looks for workflows.
pub const PLACE: &str = ".github/workflows";
/// Some editors put it in front of a file. It is no part of the first line.
const MARK: char = '\u{feff}';
/// Stands for the branch of any pull request.
const TOPIC: &str = "some/topic-of-lit";
/// What the token of a workflow may do in a repository that lets it write.
const RIGHTS: [&str; 12] = [
    "actions",
    "attestations",
    "checks",
    "contents",
    "deployments",
    "discussions",
    "issues",
    "packages",
    "pages",
    "pull-requests",
    "security-events",
    "statuses",
];
#[derive(Clone, Debug, PartialEq)]
pub enum Yaml {
    Nothing,
    Text(String),
    List(Vec<Yaml>),
    Map(Vec<(String, Yaml)>),
}
impl Yaml {
    pub fn read(text: &str) -> Self {
        let lines = text.trim_start_matches(MARK).lines().map(|l| {
            let bare = l.trim_start_matches(' ');
            (l.len() - bare.len(), bare.trim_end().to_owned())
        });
        let mut reader = Reader {
            lines: lines.collect(),
            at: 0,
            anchors: Vec::new(),
        };
        reader.block(0)
    }
    pub fn entries(&self) -> &[(String, Yaml)] {
        match self {
            Self::Map(entries) => entries,
            _ => &[],
        }
    }
    pub fn get(&self, key: &str) -> Option<&Yaml> {
        self.entries()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
    /// Whether some text in it names `word`.
    fn holds(&self, word: &str) -> bool {
        match self {
            Self::Nothing => false,
            Self::Text(text) => text.contains(word),
            Self::List(items) => items.iter().any(|i| i.holds(word)),
            Self::Map(entries) => entries
                .iter()
                .any(|(k, v)| k.contains(word) || v.holds(word)),
        }
    }
    /// What it uses of the repository it is in: actions, and workflows it calls.
    fn uses(&self) -> Vec<&str> {
        match self {
            Self::List(items) => items.iter().flat_map(Self::uses).collect(),
            Self::Map(entries) => entries
                .iter()
                .flat_map(|(key, value)| match value.text() {
                    Some(path) if key == "uses" && local(path).is_some() => vec![path],
                    _ => value.uses(),
                })
                .collect(),
            _ => vec![],
        }
    }
    /// Whether some of it does something where `push` starts it that it does not do for `pull`.
    fn only_for(&self, push: Event, pull: Event) -> bool {
        let told = |when: &str| (holds(when, push), holds(when, pull));
        match self {
            Self::Nothing => false,
            Self::Text(text) => {
                let parts = text.split("${{").skip(1).filter_map(|p| p.split_once("}}"));
                parts
                    .map(|(inner, _)| told(inner))
                    .any(|t| t == (Some(true), Some(false)))
            }
            Self::List(items) => items.iter().any(|item| item.only_for(push, pull)),
            Self::Map(entries) => entries.iter().any(|(key, value)| match value {
                // Some conditions have no braces, and one that is open can hold.
                Self::Text(when) if key == "if" => {
                    let (pushed, pulled) = told(when);
                    let asked = pushed == Some(true) && pulled.is_none();
                    pushed != Some(false) && pulled == Some(false) || asked
                }
                Self::Text(script) if key == "run" && asks_where(script) => true,
                _ => key != "concurrency" && value.only_for(push, pull),
            }),
        }
    }
    /// Whether one of its texts comes to more where `push` starts it than for `pull`.
    fn more_for(&self, push: Event, pull: Event) -> bool {
        match self {
            Self::Nothing => false,
            Self::Text(text) => more_for(text, push, pull),
            Self::List(items) => items.iter().any(|item| item.more_for(push, pull)),
            Self::Map(entries) => entries.iter().any(|(_, value)| value.more_for(push, pull)),
        }
    }
    /// A list of words, which YAML lets people write as a single word too.
    fn words(&self) -> Vec<&str> {
        match self {
            Self::Text(word) => vec![word],
            Self::List(items) => items.iter().filter_map(Self::text).collect(),
            _ => vec![],
        }
    }
}

/// The lines of a file, each with its indentation.
struct Reader {
    lines: Vec<(usize, String)>,
    at: usize,
    /// The values that others may repeat by name.
    anchors: Vec<(String, Yaml)>,
}
impl Reader {
    /// The next line that says something.
    fn next(&mut self) -> Option<(usize, String)> {
        while let Some((indent, text)) = self.lines.get(self.at) {
            // The document starts at `---`, and only `%` lines can stand before that.
            let start = *indent == 0 && (text.starts_with('%') || code(text).trim_end() == "---");
            if !start && !text.is_empty() && !text.starts_with('#') {
                return Some(self.lines[self.at].clone());
            }
            self.at += 1;
        }
        None
    }
    /// What starts at the next line, if that one is indented by `least` or more.
    fn block(&mut self, least: usize) -> Yaml {
        let Some((indent, text)) = self.next().filter(|(indent, _)| *indent >= least) else {
            return Yaml::Nothing;
        };
        if item(&text).is_some() {
            let mut items = Vec::new();
            while let Some((_, text)) = self.next().filter(|(i, _)| *i == indent) {
                let Some(rest) = item(&text) else { break };
                if rest.is_empty() || rest.starts_with('#') {
                    self.at += 1;
                } else {
                    self.lines[self.at] = (indent + text.len() - rest.len(), rest.to_owned());
                }
                items.push(self.block(indent + 1));
            }
            return Yaml::List(items);
        }
        if key(&text).is_some() {
            let mut entries = Vec::new();
            while let Some((_, text)) = self.next().filter(|(i, _)| *i == indent) {
                let Some((name, rest)) = key(&text) else {
                    break;
                };
                self.at += 1;
                entries.push((name, self.value(rest, indent)));
            }
            return Yaml::Map(entries);
        }
        self.at += 1;
        self.value(&text, least.saturating_sub(1))
    }
    /// The value that starts with `rest`, on the line of a key or an item indented by `indent`.
    fn value(&mut self, rest: &str, indent: usize) -> Yaml {
        let rest = code(rest).trim();
        if rest.is_empty() {
            return match self.next() {
                Some((i, _)) if i > indent => self.block(indent + 1),
                Some((i, text)) if i == indent && item(&text).is_some() => self.block(indent),
                _ => Yaml::Nothing,
            };
        }
        if let Some(named) = rest.strip_prefix('&') {
            let (name, rest) = named.split_once(' ').unwrap_or((named, ""));
            let value = self.value(rest, indent);
            self.anchors.push((name.to_owned(), value.clone()));
            return value;
        }
        if let Some(name) = rest.strip_prefix('*') {
            if let Some((_, value)) = self.anchors.iter().rfind(|(n, _)| n == name) {
                return value.clone();
            }
        }
        let mut whole = rest.to_owned();
        if rest.starts_with(['|', '>']) {
            // The second kind makes one line of all.
            let end = if rest.starts_with('|') { '\n' } else { ' ' };
            whole.clear();
            while let Some((i, line)) = self.lines.get(self.at) {
                if *i <= indent && !line.is_empty() {
                    break;
                }
                whole.push_str(line);
                whole.push(end);
                self.at += 1;
            }
            return Yaml::Text(whole.trim_end().to_owned());
        }
        // The closing bracket may stand under the key.
        let bracket = rest.starts_with(['[', '{']);
        let more = |(i, l): &(usize, String)| *i > indent || bracket && l.starts_with([']', '}']);
        while let Some((_, line)) = self.next().filter(more) {
            whole.push(' ');
            whole.push_str(code(&line).trim());
            self.at += 1;
        }
        match flow(&whole) {
            Some((value, "")) => value,
            _ => Yaml::Text(whole),
        }
    }
}
/// What follows the dash of a list's item.
fn item(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('-')?;
    (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim_start())
}
/// The key a line starts with, and what follows it.
fn key(line: &str) -> Option<(String, &str)> {
    let (name, rest) = match quoted(line) {
        Some((name, rest)) => (name, rest.trim_start().strip_prefix(':')?),
        None => {
            // One in the comment makes no key.
            let plain = code(line);
            let ends = |(i, _): &(usize, &str)| {
                let rest = &plain[i + 1..];
                rest.is_empty() || rest.starts_with(' ')
            };
            let (at, _) = plain.match_indices(':').find(ends)?;
            (line[..at].trim_end().to_owned(), &line[at + 1..])
        }
    };
    let plain = !name.is_empty() && !name.starts_with(['[', '{', '|', '>', '#', '&', '*', '!']);
    (plain && (rest.is_empty() || rest.starts_with(' '))).then_some((name, rest))
}
/// A line without the comment at its end.
fn code(line: &str) -> &str {
    let mut open = None;
    let mut before = ' ';
    for (i, c) in line.char_indices() {
        match open {
            Some(quote) if c == quote => open = None,
            Some(_) => {}
            None if c == '#' && before == ' ' => return &line[..i],
            None if matches!(c, '"' | '\'') && matches!(before, ' ' | '[' | '{' | ',') => {
                open = Some(c)
            }
            None => {}
        }
        before = c;
    }
    line
}
/// The quoted text `s` starts with, and what follows it.
fn quoted(s: &str) -> Option<(String, &str)> {
    let quote = s.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let mut text = String::new();
    let mut chars = s.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        if c == quote {
            if quote == '\'' && chars.next_if(|(_, next)| *next == '\'').is_some() {
                text.push('\'');
                continue;
            }
            return Some((text, &s[i + 1..]));
        }
        if c != '\\' || quote == '\'' {
            text.push(c);
            continue;
        }
        let (_, sign) = chars.next()?;
        text.push(match sign {
            'n' => '\n',
            't' => '\t',
            'x' | 'u' | 'U' => {
                let long = match sign {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let number: String = chars.by_ref().take(long).map(|(_, c)| c).collect();
                char::from_u32(u32::from_str_radix(&number, 16).ok()?)?
            }
            sign => sign,
        });
    }
    None
}
/// The value `s` starts with in YAML's flow style, and what follows it.
fn flow(s: &str) -> Option<(Yaml, &str)> {
    let s = s.trim();
    if let Some((text, rest)) = quoted(s) {
        return Some((Yaml::Text(text), rest.trim()));
    }
    let (mut rest, map) = match s.chars().next()? {
        '[' => (s[1..].trim_start(), false),
        '{' => (s[1..].trim_start(), true),
        _ => return Some((Yaml::Text(s.to_owned()), "")),
    };
    let end = if map { '}' } else { ']' };
    let (mut items, mut entries) = (Vec::new(), Vec::new());
    loop {
        if let Some(after) = rest.strip_prefix(end) {
            let value = if map {
                Yaml::Map(entries)
            } else {
                Yaml::List(items)
            };
            return Some((value, after.trim()));
        }
        // One element ends at a comma or the closing bracket; brackets and quotes nest.
        let (name, value) = match pair(rest, end) {
            Some((name, value)) => (Some(name), value),
            None => (None, rest),
        };
        let value = if value.starts_with(['[', '{', '"', '\'']) {
            let (value, after) = flow(value)?;
            rest = after;
            value
        } else {
            let at = value.find([',', end])?;
            rest = &value[at..];
            match value[..at].trim() {
                "" => Yaml::Nothing,
                word => Yaml::Text(word.to_owned()),
            }
        };
        match name {
            Some(name) if map => entries.push((name, value)),
            Some(name) => items.push(Yaml::Map(vec![(name, value)])),
            None if map => entries.push((value.text()?.to_owned(), Yaml::Nothing)),
            None => items.push(value),
        }
        rest = match rest.strip_prefix(',') {
            Some(after) => after.trim_start(),
            None if rest.starts_with(end) => rest,
            None => return None,
        };
    }
}

/// The name of the pair that `s`, inside brackets closed by `end`, starts with, and what follows it.
fn pair(s: &str, end: char) -> Option<(String, &str)> {
    if let Some((name, rest)) = quoted(s) {
        return Some((name, rest.trim_start().strip_prefix(':')?.trim_start()));
    }
    let element = &s[..s.find([',', end])?];
    let at = element.find(": ");
    let at = at.or(element.strip_suffix(':').map(str::len))?;
    (!s.starts_with(['[', '{'])).then(|| (s[..at].trim().to_owned(), s[at + 1..].trim_start()))
}

/// A concurrency group of a workflow or one of its jobs.
#[derive(Debug, PartialEq)]
pub struct Group<'a> {
    /// As it is written.
    pub said: &'a str,
    /// What it comes to in a batch.
    pub here: String,
    /// Whether a run that is new in it stops the one before.
    pub cancels: Option<bool>,
    /// All that wait in it get their turn.
    pub queues: bool,
    /// Whether what it belongs to runs for a batch.
    pub runs: Option<bool>,
}
impl<'a> Group<'a> {
    fn read(part: &'a Yaml, runs: Option<bool>) -> Option<Self> {
        let how = part.get("concurrency")?;
        let word = |key: &str| how.get(key).and_then(Yaml::text);
        let said = how.text().or_else(|| how.get("group")?.text())?;
        let cancels = word("cancel-in-progress");
        Some(Self {
            said,
            here: in_batch(said),
            cancels: cancels.map_or(Some(false), |when| holds(when, Event::Batch)),
            queues: word("queue") == Some("max"),
            runs,
        })
    }
}
/// What a job looks at, as far as what it uses tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum About {
    /// The pull request itself, such as its title.
    Pull,
    /// It does not say. It may have the code tested elsewhere.
    Unsaid,
    /// The code.
    Code,
}
/// A job that runs for one event and not for another.
#[derive(Debug, PartialEq)]
pub struct Only {
    /// The name of its check.
    pub check: String,
    /// The workflow it is in.
    pub file: String,
    pub about: About,
    /// Whether it runs for any of them, and also for what lands.
    pub tests: bool,
    /// Whether it can run for what lands: for a push to the branch or in GitHub's merge queue.
    pub lands: bool,
    /// The other jobs that would run if it did, and whether these do more than to collect how others
    /// went.
    pub holds: Vec<(String, bool)>,
}
/// A job that waits for another, by itself or through others.
#[derive(Debug, PartialEq)]
pub struct Waiting {
    /// The name of its check.
    pub check: String,
    /// The workflow it is in.
    pub file: String,
    /// Whether a batch has it, or None where that is open.
    pub runs: Option<bool>,
    /// Whether it notices when the other is skipped. A job that calls a workflow passes without some
    /// of what is in there.
    pub notices: bool,
}
/// A step that can run for a batch.
struct Step<'a> {
    /// The name of its job's check, and the workflow that is in.
    check: String,
    file: &'a str,
    how: &'a Yaml,
    /// Nothing that only shows then can keep it from running.
    sure: bool,
    /// The name of the artifact it uploads.
    uploads: Option<String>,
}
impl Step<'_> {
    fn uses(&self) -> &str {
        self.how.get("uses").and_then(Yaml::text).unwrap_or("")
    }
}
/// A job that can report a check.
#[derive(Debug, PartialEq)]
pub struct Named {
    /// What tells it from the others: its id, after those of the jobs that lead to its workflow.
    pub id: String,
    /// Under which names it reports only shows once it runs: another job works out its matrix, its
    /// name is all expression, or it is in a workflow elsewhere.
    pub open: bool,
    /// Whether it runs, or None where that only shows then.
    pub runs: Option<bool>,
    /// Whether its run is as good as if it had passed where it fails (`continue-on-error`), or None
    /// where that is open.
    pub may_fail: Option<bool>,
}
/// One workflow file, or an action of the repository.
#[derive(Clone)]
pub struct Workflow {
    /// Its name among the workflows. Of anything else it is the path.
    pub file: String,
    /// The name GitHub shows for it.
    pub name: String,
    pub text: String,
    on: Vec<(String, Yaml)>,
    doc: Yaml,
    /// The workflows and actions of the repository that it uses, by how it names them.
    uses: BTreeMap<String, Workflow>,
    /// The ids of its jobs that run for what lands, too: they cannot be about a pull request alone.
    lands: BTreeSet<String>,
    /// What its inputs are where a workflow calls it that gives it none.
    bare: Inputs,
}
impl Workflow {
    pub fn read(file: &str, text: String) -> Self {
        let doc = Yaml::read(&text);
        let name = doc.get("name").and_then(Yaml::text).map(str::to_owned);
        let mut read = Self {
            file: file.to_owned(),
            name: name.unwrap_or_else(|| format!("{PLACE}/{file}")),
            on: triggers(&doc),
            text,
            doc,
            uses: BTreeMap::new(),
            lands: BTreeSet::new(),
            bare: Inputs::default(),
        };
        let mut bare = read.given(&Yaml::Nothing, Event::Batch).unwrap_or_default();
        for (name, _) in read.asks("workflow_call") {
            bare.ask(name);
        }
        read.bare = bare;
        read
    }
    /// Puts another text in its place, that uses the same.
    fn rewrite(&mut self, text: String) {
        let uses = std::mem::take(&mut self.uses);
        let lands = std::mem::take(&mut self.lands);
        *self = Self {
            uses,
            lands,
            ..Self::read(&self.file, text)
        };
    }
    /// What starts it for a batch: lit's own workflow calls it, and gives it no inputs.
    pub fn batch(&self) -> Event<'_> {
        Event::Called(&Event::Batch, Some(&self.bare))
    }
    /// Has it know which of its jobs run for what lands on `branch`, too: for a push there, or in
    /// GitHub's merge queue.
    pub fn know(&mut self, branch: &str) {
        let push = self.runs_for("push", branch).then_some(Event::Push(branch));
        let queue = self.has("merge_group").then_some(Event::Queue(branch));
        let mut lands = BTreeSet::new();
        for event in push.into_iter().chain(queue) {
            let runs = self.running(event).into_iter();
            let runs = runs.filter(|(_, runs)| *runs != Some(false));
            lands.extend(runs.map(|(id, _)| id.to_owned()));
        }
        self.lands = lands;
    }
    /// Has it take none of its jobs to be about the pull request alone, since someone says that they
    /// are tests.
    pub fn trust(&mut self) {
        self.lands = self.jobs().iter().map(|(id, _)| id.clone()).collect();
    }
    /// Has it know what it uses of the repository, and what that uses. `at` reads what is at a path;
    /// `above` is what led here, since those that go in a circle never run.
    pub fn follow(&mut self, at: &dyn Fn(&str) -> Option<Self>, above: &[&str]) {
        let mut uses = BTreeMap::new();
        for path in self.doc.uses().into_iter().filter(|p| !above.contains(p)) {
            if let Some(mut found) = at(path) {
                found.follow(at, &[above, &[path]].concat());
                uses.insert(path.to_owned(), found);
            }
        }
        self.uses = uses;
    }
    /// It and all that it uses of the repository, each file once.
    pub fn files(&self) -> Vec<&Self> {
        once(self, self.uses.values().flat_map(Self::files))
    }
    /// The workflow of the repository that `job` calls.
    fn called(&self, job: &Yaml) -> Option<&Self> {
        let called = self.uses.get(job.get("uses")?.text()?);
        called.filter(|w| !w.jobs().is_empty())
    }
    /// It and the workflows of the repository that it calls where `event` starts it, each once.
    pub fn calls(&self, event: Event) -> Vec<&Self> {
        let runs = self.running(event);
        let jobs = self.jobs().iter();
        let jobs = jobs.filter(|(id, _)| runs[id.as_str()] != Some(false));
        let called = jobs.filter_map(|(_, job)| {
            let called = self.called(job)?;
            Some(called.inside(job, event, |w, event| w.calls(event)))
        });
        once(self, called.flatten())
    }
    /// What `job`, which calls it, fills in for its inputs. None if it is an action.
    fn given(&self, job: &Yaml, event: Event) -> Option<Inputs> {
        let mut given = Inputs::default();
        let asked = self.trigger("workflow_call")?.get("inputs");
        for (name, how) in asked.map_or(&[][..], Yaml::entries) {
            let kind = how.get("type").and_then(Yaml::text).unwrap_or("");
            let value = job.get("with").and_then(|with| with.get(name));
            let value = value.or(how.get("default")).and_then(Yaml::text);
            given.add(name, kind, value, event);
        }
        Some(given)
    }
    /// Asks something of it as `job` calls it where `event` started that.
    fn inside<'a, T>(
        &'a self,
        job: &Yaml,
        event: Event,
        ask: impl FnOnce(&'a Self, Event) -> T,
    ) -> T {
        self.inside_all(job, &[event], |w, events| ask(w, events[0]))
    }
    /// The same, where each of `events` can.
    fn inside_all<'a, T>(
        &'a self,
        job: &Yaml,
        events: &[Event],
        ask: impl FnOnce(&'a Self, &[Event]) -> T,
    ) -> T {
        let given: Vec<_> = events.iter().map(|e| self.given(job, *e)).collect();
        let events = events.iter().zip(&given);
        let events = events.map(|(event, given)| Event::Called(event, given.as_ref()));
        ask(self, &events.collect::<Vec<_>>())
    }
    /// The workflows its jobs call that are not in the repository, or not where it says.
    pub fn unread(&self) -> Vec<&str> {
        let jobs = self.jobs().iter().map(|(_, job)| job);
        let calls = jobs.filter(|job| self.called(job).is_none());
        calls.filter_map(|job| job.get("uses")?.text()).collect()
    }
    pub fn has(&self, trigger: &str) -> bool {
        self.trigger(trigger).is_some()
    }
    fn trigger(&self, name: &str) -> Option<&Yaml> {
        self.on.iter().find(|(n, _)| n == name).map(|(_, how)| how)
    }
    /// The words of the filter `kind` that `event` has.
    pub fn filter(&self, event: &str, kind: &str) -> Vec<&str> {
        let found = self.trigger(event).and_then(|how| how.get(kind));
        found.map_or(vec![], Yaml::words)
    }
    /// Whether a push to `branch`, or a pull request into it, starts this workflow, whatever files
    /// it changes.
    pub fn runs_for(&self, event: &str, branch: &str) -> bool {
        let Some(how) = self.trigger(event) else {
            return false;
        };
        let only = self.filter(event, "branches");
        let not = self.filter(event, "branches-ignore");
        // A filter for tags alone leaves out every branch.
        let tags = how.get("tags").or(how.get("tags-ignore")).is_some();
        let closed = event.starts_with("pull_request")
            && how.get("types").is_some()
            && !self
                .filter(event, "types")
                .iter()
                .any(|t| matches!(*t, "opened" | "synchronize"));
        if closed || (tags && only.is_empty() && not.is_empty()) {
            return false;
        }
        (only.is_empty() || among(&only, branch)) && !among(&not, branch)
    }
    /// Whether it passes over some of what starts it for the files that changes.
    /// Whether the end of a run of the workflow called `name` on `branch` starts this one.
    pub fn follows(&self, name: &str, branch: &str) -> bool {
        self.runs_for("workflow_run", branch)
            && among(&self.filter("workflow_run", "workflows"), name)
    }
    /// Whether the end of a run of the workflow called `name` starts this one. None if it waits for no
    /// workflow at all.
    pub fn hears(&self, name: &str) -> Option<bool> {
        let named = self.filter("workflow_run", "workflows");
        (!named.is_empty()).then(|| among(&named, name))
    }
    /// Whether `trigger` asks for an input that has to be filled in.
    pub fn needs_input(&self, trigger: &str) -> bool {
        self.asks(trigger).next().is_some()
    }
    fn asks(&self, trigger: &str) -> impl Iterator<Item = &(String, Yaml)> {
        let inputs = self.trigger(trigger).and_then(|how| how.get("inputs"));
        inputs
            .map_or(&[][..], Yaml::entries)
            .iter()
            .filter(|(_, i)| {
                i.get("required").and_then(Yaml::text) == Some("true") && i.get("default").is_none()
            })
    }
    /// Whether `trigger` takes inputs.
    pub fn takes_input(&self, trigger: &str) -> bool {
        let inputs = self.trigger(trigger).and_then(|how| how.get("inputs"));
        inputs.is_some_and(|i| !i.entries().is_empty())
    }
    fn jobs(&self) -> &[(String, Yaml)] {
        self.doc.get("jobs").map_or(&[], Yaml::entries)
    }
    /// Whether each of its jobs runs when `event` starts it, or None where that is open.
    fn running(&self, event: Event) -> BTreeMap<&str, Option<bool>> {
        self.running_with(event, None)
    }
    /// The same if the job `there` ran.
    fn running_with(&self, event: Event, there: Option<&str>) -> BTreeMap<&str, Option<bool>> {
        let jobs = self.jobs().iter();
        let mut found: BTreeMap<_, _> = jobs.map(|(id, _)| (id.as_str(), None)).collect();
        // A job is skipped with one that it waits for, unless it asks how that went.
        let asks = |job: &Yaml| {
            let how = ["always(", "cancelled(", "failure("];
            job.get("if")
                .is_some_and(|c| how.iter().any(|f| c.holds(f)))
        };
        loop {
            let before = found.clone();
            let skipped = before.iter().filter(|(_, runs)| **runs == Some(false));
            let skipped = skipped.map(|(id, _)| *id).collect();
            let event = Event::Skipped(&event, &skipped);
            for (id, job) in self.jobs() {
                let when = job.get("if");
                let when = when.map_or(Some(true), |c| holds(c.text()?, event));
                let needs = job.get("needs").filter(|_| !asks(job));
                let needs = needs.map_or(vec![], Yaml::words);
                let all = needs.iter().map(|n| before.get(n).copied().flatten());
                let all: Vec<_> = all.chain([when]).collect();
                let so = match all.contains(&Some(false)) {
                    _ if there == Some(id) => Some(true),
                    true => Some(false),
                    false => all.iter().all(Option::is_some).then_some(true),
                };
                found.insert(id, so);
            }
            if found == before {
                return found;
            }
        }
    }
    /// Whether it starts for a pull request into `branch`. A push to its own branch does that too.
    pub fn runs_for_pulls(&self, branch: &str) -> bool {
        self.runs_for("pull_request", branch) || self.runs_for("push", TOPIC)
    }
    /// What starts it for a pull request into `branch`.
    pub fn pulls<'a>(&self, branch: &'a str) -> Vec<Event<'a>> {
        let push = self.runs_for("push", TOPIC).then_some(Event::Push(TOPIC));
        let pull = self.runs_for("pull_request", branch);
        let pull = pull.then_some(Event::Pull(branch));
        pull.into_iter().chain(push).collect()
    }
    /// The jobs that a pull request into `branch` can have and a batch cannot. One that `tests` runs
    /// for any of them, and not because they are pull requests: GitHub's merge queue has it too or,
    /// where that starts nothing here, a push to `branch`.
    pub fn pulls_only(&self, branch: &str) -> Vec<Only> {
        let pulls = self.pulls(branch);
        let landing = match self.has("merge_group") {
            true => Event::Queue(branch),
            false => Event::Push(branch),
        };
        let plain = pulls.iter().map(Event::Plain).collect();
        let both = [plain, vec![Event::Plain(&landing)]];
        let both = both.map(|events| self.only(&events, self.batch()));
        let starts = self.has("merge_group") || self.runs_for("push", branch);
        let lands = self.only(&[landing], self.batch());
        let mut found = self.only(&pulls, self.batch());
        for only in &mut found {
            let same = |o: &Only| o.check == only.check && o.file == only.file;
            only.tests &= both.iter().all(|all| all.iter().any(same));
            only.lands = starts && lands.iter().any(same);
        }
        found
    }
    /// The jobs that GitHub's merge queue for `branch` can have, and neither a pull request nor a
    /// batch.
    pub fn queue_only(&self, branch: &str) -> Vec<Only> {
        if !self.has("merge_group") {
            return vec![];
        }
        let pulls = self.pulls_only(branch);
        let mut only = self.only(&[Event::Queue(branch)], self.batch());
        only.retain(|only| pulls.iter().all(|pull| pull.check != only.check));
        only
    }
    /// The jobs that can run for one of `events` and not for `other`.
    fn only(&self, events: &[Event], other: Event) -> Vec<Only> {
        let runs = events.iter().map(|event| (*event, self.running(*event)));
        let (runs, others) = (runs.collect::<Vec<_>>(), self.running(other));
        let mut found = Vec::new();
        for (id, job) in self.jobs() {
            let name = shown(id, job);
            let can = runs.iter().filter(|(_, r)| r[id.as_str()] != Some(false));
            let can: Vec<_> = can.map(|(event, _)| *event).collect();
            if can.is_empty() {
                continue;
            }
            if others[id.as_str()] == Some(false) {
                let with = self.running_with(other, Some(id));
                let holds = self.jobs().iter().filter(|(o, _)| {
                    o != id && others[o.as_str()] == Some(false) && with[o.as_str()] != Some(false)
                });
                let holds = holds.map(|(o, job)| (shown(o, job).to_owned(), self.works(job)));
                let about = self.about_job(id, job);
                found.push(Only {
                    check: name.to_owned(),
                    file: self.file.clone(),
                    about,
                    tests: about != About::Pull && !self.previews(job) && !talks(job),
                    lands: false,
                    holds: holds.collect(),
                });
            } else if let Some(called) = self.called(job) {
                let inner = called.inside_all(job, &can, |w, can| {
                    w.inside(job, other, |w, other| w.only(can, other))
                });
                let front = front(id, job);
                found.extend(inner.into_iter().map(|only| {
                    Only {
                        check: format!("{front}{}", only.check),
                        holds: { only.holds.iter() }
                            .map(|(name, code)| (format!("{front}{name}"), *code))
                            .collect(),
                        ..only
                    }
                }));
            }
        }
        // Several jobs can have one name.
        let mut seen = BTreeSet::new();
        found.retain(|only| seen.insert((only.check.clone(), only.file.clone(), only.about)));
        found
    }
    /// The jobs that wait for the one of the check `name`.
    pub fn waiting(&self, name: &str) -> Vec<Waiting> {
        self.waiting_for(name, self.batch())
    }
    fn waiting_for(&self, name: &str, event: Event) -> Vec<Waiting> {
        let runs = self.running(event);
        let (mut found, mut line, mut same) = (Vec::new(), Vec::new(), Vec::new());
        for (id, job) in self.jobs() {
            let shown = shown(id, job);
            if let Some(called) = self.called(job) {
                let front = front(id, job);
                for rest in within(shown, name) {
                    let (inner, all) = called.inside(job, event, |w, event| {
                        let mut runs = w.running(event).into_values();
                        let all = runs.all(|runs| runs == Some(false));
                        (w.waiting_for(rest, event), all)
                    });
                    found.extend(inner.into_iter().map(|w| Waiting {
                        check: format!("{front}{}", w.check),
                        ..w
                    }));
                    line.push(id.as_str());
                    same.extend(all.then_some(id.as_str()));
                }
            } else if shown == name || goes_by(shown, name) {
                line.push(id);
                same.push(id);
            }
        }
        let same = self.behind(same);
        let behind = self.behind(line).into_iter();
        found.extend(behind.map(|(id, job)| Waiting {
            check: shown(id, job).to_owned(),
            file: self.file.clone(),
            runs: runs[id],
            notices: same.iter().any(|(other, _)| *other == id),
        }));
        found
    }
    /// The jobs that wait for one of `line`, by themselves or through others.
    fn behind<'a>(&'a self, mut line: Vec<&'a str>) -> Vec<(&'a str, &'a Yaml)> {
        let (mut found, mut at) = (Vec::new(), 0);
        while let Some(id) = line.get(at).copied() {
            for (other, job) in self.jobs() {
                let needs = job.get("needs").map_or(vec![], Yaml::words);
                if needs.contains(&id) && !line.contains(&other.as_str()) {
                    line.push(other);
                    found.push((other.as_str(), job));
                }
            }
            at += 1;
        }
        found
    }
    /// Whether a job that does more than collect how others went waits for the job `id`.
    fn serves(&self, id: &str) -> bool {
        self.behind(vec![id]).iter().any(|(_, job)| self.works(job))
    }
    /// The action of the repository that `uses: path` names.
    fn action(&self, path: &str) -> Option<&Self> {
        self.uses.get(path).filter(|w| w.jobs().is_empty())
    }
    /// `job`, and what the actions of the repository that it uses do.
    fn parts<'a>(&'a self, job: &'a Yaml) -> Vec<&'a Yaml> {
        let mut parts = vec![job];
        for action in job.uses().into_iter().filter_map(|path| self.action(path)) {
            let runs = action.doc.get("runs");
            parts.extend(runs.map_or(vec![], |runs| action.parts(runs)));
        }
        parts
    }
    /// Whether a job fetches the code, or has another workflow do its work.
    fn works(&self, job: &Yaml) -> bool {
        let code = |part: &&Yaml| CODE.iter().any(|sign| part.holds(sign));
        job.get("uses").is_some() || self.parts(job).iter().any(code)
    }
    /// Whether a job puts out a package to try.
    fn previews(&self, job: &Yaml) -> bool {
        self.parts(job).iter().any(|part| part.holds("pkg-pr-new"))
    }
    /// What the job `id` looks at. One that collects how others went stands for these.
    fn looks(&self, id: &str, job: &Yaml) -> About {
        let parts = self.parts(job);
        let steps: Vec<_> = parts.iter().filter_map(|part| part.get("steps")).collect();
        let actions = steps.iter().flat_map(|steps| match steps {
            Yaml::List(steps) => steps.as_slice(),
            _ => &[],
        });
        let actions = actions.map(|step| step.get("uses")?.text());
        let actions: Vec<_> = actions.collect();
        // Only at what the pull request changes in the code, if it does nothing else.
        let part = |action: &Option<&str>| {
            let parts = ["checkout", "harden-runner", "dependency-review"];
            action.is_some_and(|name| parts.iter().any(|part| name.contains(part)))
        };
        if job.holds("dependency-review-action") && actions.iter().all(part) {
            return About::Pull;
        }
        if self.works(job) || job.get("needs").is_some() {
            return About::Code;
        }
        let asks = |part: &&Yaml| ASKS.iter().any(|sign| part.holds(sign));
        let named = |action: &str| {
            let name = action.split('@').next().unwrap_or(action);
            let name = name.to_ascii_lowercase();
            ACTIONS.iter().any(|word| name.contains(word))
        };
        let mut names = actions.into_iter().flatten();
        let pull = steps.iter().chain(&job.get("env")).any(asks) || names.any(named);
        match pull && !self.lands.contains(id) {
            true => About::Pull,
            false => About::Unsaid,
        }
    }
    /// The steps that `event` can have run, those in the workflows it calls among them.
    fn steps(&self, event: Event) -> Vec<Step<'_>> {
        let runs = self.running(event);
        let mut found = Vec::new();
        for (id, job) in self.jobs() {
            let runs = runs[id.as_str()];
            if runs == Some(false) {
                continue;
            }
            if let Some(called) = self.called(job) {
                let (front, inner) = (
                    front(id, job),
                    called.inside(job, event, |w, event| w.steps(event)),
                );
                found.extend(inner.into_iter().map(|step| Step {
                    check: format!("{front}{}", step.check),
                    sure: step.sure && runs.is_some(),
                    ..step
                }));
            }
            found.extend(self.steps_of(job, shown(id, job), runs.is_some(), event));
        }
        found
    }
    /// Those of `part`, a job with the check `check` or an action that it uses, and of the actions of
    /// the repository that these use.
    fn steps_of<'a>(
        &'a self,
        part: &'a Yaml,
        check: &str,
        sure: bool,
        event: Event,
    ) -> Vec<Step<'a>> {
        let Some(Yaml::List(steps)) = part.get("steps") else {
            return vec![];
        };
        let mut found = Vec::new();
        for how in steps {
            let when = how.get("if");
            let when = when.map_or(Some(true), |c| holds(c.text()?, event));
            if when == Some(false) {
                continue;
            }
            let step = Step {
                check: check.to_owned(),
                file: &self.file,
                how,
                sure: sure && when.is_some(),
                uploads: uploads(how, event),
            };
            let (sure, action) = (step.sure, self.action(step.uses()));
            found.push(step);
            let runs = action.and_then(|action| Some((action, action.doc.get("runs")?)));
            if let Some((action, runs)) = runs {
                let event = Event::Called(&event, None);
                found.extend(action.steps_of(runs, check, sure, event));
            }
        }
        found
    }
    /// The names of the artifacts that it uploads for a batch, and whether it surely does. A run can
    /// have each name once.
    pub fn uploads(&self) -> Vec<(String, bool)> {
        let steps = self.steps(self.batch()).into_iter();
        steps
            .filter_map(|step| Some((step.uploads?, step.sure)))
            .collect()
    }
    /// The jobs that fetch all the artifacts of a batch, whichever test they are of.
    pub fn fetches_all(&self) -> Vec<String> {
        let mut found = Vec::new();
        for step in self.steps(self.batch()) {
            let with = step.how.get("with");
            let some = ["name", "pattern", "artifact-ids", "run-id"];
            let some = some
                .iter()
                .any(|key| with.is_some_and(|w| w.get(key).is_some()));
            let fetches = step.uses().starts_with("actions/download-artifact@");
            if fetches && !some && !found.contains(&step.check) {
                found.push(step.check);
            }
        }
        found
    }
    /// The jobs that have an action find out what changed without the code being there: for a pull
    /// request it asks GitHub, and for all else Git. Each with its workflow and whether it surely
    /// does so for a batch.
    pub fn blind(&self) -> Vec<(String, &str, bool)> {
        let (mut seen, mut found) = (Vec::new(), Vec::new());
        for step in self.steps(self.batch()) {
            let finds = ["dorny/paths-filter@", "tj-actions/changed-files@"];
            if CODE.iter().any(|sign| step.how.holds(sign)) {
                seen.push(step.check);
            } else if finds.iter().any(|name| step.uses().starts_with(name))
                && !seen.contains(&step.check)
            {
                found.push((step.check, step.file, step.sure));
            }
        }
        found
    }
    /// The jobs whose failure counts for a pull request into `branch` and may not for a batch, by
    /// their `continue-on-error`, each with its workflow and whether that is sure.
    pub fn excused(&self, branch: &str) -> Vec<(String, &str, bool)> {
        self.excused_for(&self.pulls(branch), self.batch())
    }
    fn excused_for(&self, pulls: &[Event], batch: Event) -> Vec<(String, &str, bool)> {
        let runs = self.running(batch);
        let mut found = Vec::new();
        for (id, job) in self.jobs() {
            let when = job.get("continue-on-error").and_then(Yaml::text);
            let may = |event| when.map_or(Some(false), |when| holds(when, event));
            if runs[id.as_str()] == Some(false) {
                continue;
            }
            if let Some(called) = self.called(job) {
                let inner = called.inside_all(job, pulls, |w, pulls| {
                    w.inside(job, batch, |w, batch| w.excused_for(pulls, batch))
                });
                let (front, inner) = (front(id, job), inner.into_iter());
                found.extend(inner.map(|(n, f, sure)| (format!("{front}{n}"), f, sure)));
            } else if pulls.iter().any(|event| may(*event) == Some(false))
                && may(batch) != Some(false)
            {
                let sure = may(batch) == Some(true);
                found.push((shown(id, job).to_owned(), self.file.as_str(), sure));
            }
        }
        found
    }
    /// The jobs that can run for a batch and say elsewhere who they are: in an environment, or with a
    /// token for that (`id-token: write`). There they are not the pull request they were.
    pub fn signs_in(&self) -> Vec<String> {
        self.each_job(self.batch(), &|w, _, job| {
            let rights = job.get("permissions").or(w.doc.get("permissions"));
            let token = rights.is_some_and(|r| {
                let all = r.text() == Some("write-all");
                all || r.get("id-token").and_then(Yaml::text) == Some("write")
            });
            (token || job.get("environment").is_some()).then_some(true)
        })
    }
    /// The jobs that can run for a batch, do something and do not say what they look at.
    pub fn unsaid(&self) -> Vec<String> {
        self.each_job(self.batch(), &|w, id, job| match w.serves(id) {
            true => Some(false),
            false => (w.looks(id, job) == About::Unsaid && !talks(job)).then_some(true),
        })
    }
    /// The jobs about the pull request itself that a batch, which has none, can have as well, and
    /// whether others with the code wait for them.
    pub fn pulls_too(&self) -> Vec<(String, bool)> {
        self.pulls_in(self.batch())
    }
    fn pulls_in(&self, event: Event) -> Vec<(String, bool)> {
        let runs = self.running(event);
        let mut found = Vec::new();
        for (id, job) in self.jobs() {
            let serves = self.serves(id);
            match self.called(job) {
                _ if runs[id.as_str()] == Some(false) => {}
                Some(called) => {
                    let inner = called.inside(job, event, |w, event| w.pulls_in(event));
                    let (front, inner) = (front(id, job), inner.into_iter());
                    found.extend(inner.map(|(n, s)| (format!("{front}{n}"), s || serves)));
                }
                None if self.looks(id, job) == About::Pull => {
                    found.push((shown(id, job).to_owned(), serves));
                }
                None => {}
            }
        }
        found
    }
    /// The checks of the jobs that `event` can have and that are what `is` says. Where that says
    /// nothing of one that calls a workflow, those in there are asked.
    fn each_job(
        &self,
        event: Event,
        is: &dyn Fn(&Self, &str, &Yaml) -> Option<bool>,
    ) -> Vec<String> {
        let runs = self.running(event);
        let mut found = Vec::new();
        for (id, job) in self.jobs() {
            if runs[id.as_str()] == Some(false) {
                continue;
            }
            match (is(self, id, job), self.called(job)) {
                (Some(true), _) => found.push(shown(id, job).to_owned()),
                (None, Some(called)) => {
                    let inner = called.inside(job, event, |w, event| w.each_job(event, is));
                    let (front, inner) = (front(id, job), inner.into_iter());
                    found.extend(inner.map(|name| format!("{front}{name}")));
                }
                _ => {}
            }
        }
        let mut seen = BTreeSet::new();
        found.retain(|name| seen.insert(name.clone()));
        found
    }
    /// Its jobs, and those of the workflows it calls, that can report the check `name` where `event`
    /// starts it.
    pub fn named(&self, name: &str, event: Event) -> Vec<Named> {
        let sure = self.find(name, event, false);
        match sure.is_empty() {
            true => self.find(name, event, true),
            false => sure,
        }
    }
    /// `any`: those whose names say nothing, too.
    fn find(&self, name: &str, event: Event, any: bool) -> Vec<Named> {
        let mut found = Vec::new();
        let runs = self.running(event);
        for (id, job) in self.jobs() {
            let (shown, runs) = (shown(id, job), runs[id.as_str()]);
            let fits = |name: &str| goes_by(shown, name) || any && all_open(shown);
            let matrix = job.get("strategy").and_then(|s| s.get("matrix"));
            let worked_out = matrix.is_some_and(|m| m.holds("${{"));
            let Some(called) = self.called(job) else {
                // Nothing stands behind the name of a job that calls nothing.
                let calls = job.get("uses").is_some();
                if fits(name) && (calls || all_open(shown) || alone(shown, name)) {
                    let may_fail = job.get("continue-on-error").and_then(Yaml::text);
                    found.push(Named {
                        id: id.clone(),
                        open: worked_out || calls || all_open(shown),
                        runs,
                        may_fail: may_fail.map_or(Some(false), |when| holds(when, event)),
                    });
                }
                continue;
            };
            let cuts = name.match_indices(WITHIN);
            let mut inner: Vec<_> = cuts
                .filter(|(at, _)| fits(&name[..*at]))
                .flat_map(|(at, sign)| {
                    let rest = &name[at + sign.len()..];
                    called.inside(job, event, |w, event| w.find(rest, event, any))
                })
                .map(|job| Named {
                    id: format!("{id}{WITHIN}{}", job.id),
                    open: job.open || worked_out,
                    runs: match (runs, job.runs) {
                        (Some(false), _) | (_, Some(false)) => Some(false),
                        (Some(true), Some(true)) => Some(true),
                        _ => None,
                    },
                    may_fail: job.may_fail,
                })
                .collect();
            // Where it is skipped, it shows by its own name.
            if inner.is_empty() && fits(name) && alone(shown, name) {
                inner.push(Named {
                    id: id.clone(),
                    open: false,
                    runs,
                    may_fail: Some(false),
                });
            }
            found.append(&mut inner);
        }
        found
    }
    /// The jobs that have to be over before the one with this `id` starts, by itself or through others, as
    /// `Named::id` has them. One that calls a workflow stands for all that has.
    pub fn ahead(&self, id: &str) -> Vec<String> {
        let (first, inner) = match id.split_once(WITHIN) {
            Some((first, inner)) => (first, Some(inner)),
            None => (id, None),
        };
        let job = |id: &str| self.jobs().iter().find(|(i, _)| i == id).map(|(_, j)| j);
        let (mut line, mut at) = (vec![first], 0);
        while let Some(id) = line.get(at) {
            let needs = job(id).and_then(|j| j.get("needs"));
            for id in needs.map_or(vec![], Yaml::words) {
                if !line.contains(&id) {
                    line.push(id);
                }
            }
            at += 1;
        }
        let mut found: Vec<_> = line[1..].iter().map(|id| (*id).to_owned()).collect();
        let called = job(first).and_then(|j| self.called(j));
        if let (Some(inner), Some(called)) = (inner, called) {
            let inside = called.ahead(inner).into_iter();
            found.extend(inside.map(|id| format!("{first}{WITHIN}{id}")));
        }
        found
    }
    /// Whether the check `name` is one of the jobs `ids`, or of a workflow that one of them calls.
    pub fn is_among(&self, ids: &[String], name: &str, event: Event) -> bool {
        self.named(name, event).iter().any(|job| {
            let rest = |id: &String| Some(job.id.strip_prefix(id)?.to_owned());
            let its = |rest: String| rest.is_empty() || rest.starts_with(WITHIN);
            ids.iter().filter_map(rest).any(its)
        })
    }
    /// Which job of which workflow the check `name` in one of its runs is: the file of the workflow of
    /// this repository that one of its jobs calls, or its own, and what that one by itself calls the
    /// job. No file where it calls one that is elsewhere, or has no job of that name.
    pub fn place<'n>(&'n self, name: &'n str) -> (Option<&'n str>, &'n str) {
        for (id, job) in self.jobs() {
            let shown = shown(id, job);
            if job.get("uses").is_none() {
                if goes_by(shown, name) && alone(shown, name) {
                    return (Some(&self.file), name);
                }
                continue;
            }
            let file = self.called(job).map(|w| w.file.as_str());
            if let Some(rest) = within(shown, name).next() {
                return (file, rest);
            }
            if goes_by(shown, name) {
                return (file, ""); // it was skipped
            }
        }
        (None, name.split_once(WITHIN).map_or(name, |(_, rest)| rest))
    }
    /// What the job that reports the check `name` looks at, or None where none of its jobs does.
    pub fn reports(&self, name: &str) -> Option<About> {
        let about = |(id, job): &(String, Yaml)| {
            let shown = shown(id, job);
            let about = match self.called(job) {
                Some(called) => within(shown, name).find_map(|name| called.reports(name)),
                None => goes_by(shown, name).then(|| self.looks(id, job)),
            };
            about.map(|about| self.serving(id, about))
        };
        self.jobs().iter().filter_map(about).max()
    }
    /// Whether the job that reports the check `name` only says something, as one does that a second
    /// workflow has for the pull requests that a filter for paths keeps from the real one.
    pub fn idle(&self, name: &str) -> bool {
        let mut its = self.jobs().iter().filter(|(id, job)| {
            let shown = shown(id, job);
            goes_by(shown, name) || all_open(shown)
        });
        its.next().is_some_and(|(_, job)| talks(job)) && its.all(|(_, job)| talks(job))
    }
    /// What it looks at: the code, if one of its jobs does.
    pub fn about(&self) -> About {
        let jobs = self.jobs().iter();
        let jobs = jobs.map(|(id, job)| self.about_job(id, job));
        jobs.max().unwrap_or(About::Pull)
    }
    fn about_job(&self, id: &str, job: &Yaml) -> About {
        let about = match self.called(job) {
            Some(called) if job.get("needs").is_none() => called.about(),
            _ => self.looks(id, job),
        };
        self.serving(id, about)
    }
    /// `about` for the job `id`. One that others with the code wait for is part of what they do.
    fn serving(&self, id: &str, about: About) -> About {
        match self.serves(id) {
            true => About::Code,
            false => about,
        }
    }
    /// Whether none of its jobs can run where `event` starts it.
    pub fn rests(&self, event: Event) -> bool {
        let (runs, jobs) = (self.running(event), self.jobs());
        let rests = |(id, job): &(String, Yaml)| {
            let called = self.called(job);
            let inside = |called: &Self| called.inside(job, event, |w, event| w.rests(event));
            runs[id.as_str()] == Some(false) || called.is_some_and(inside)
        };
        !jobs.is_empty() && jobs.iter().all(rests)
    }
    /// The jobs that a push to `branch` can start and lit, after a landing there, cannot.
    pub fn pushes_only(&self, branch: &str) -> Vec<String> {
        let only = self.only(&[Event::Push(branch)], Event::Landing(branch));
        only.into_iter().map(|only| only.check).collect()
    }
    /// The other way round: those that only run where someone starts it, as lit does then.
    pub fn landings_only(&self, branch: &str) -> Vec<String> {
        let only = self.only(&[Event::Landing(branch)], Event::Push(branch));
        only.into_iter().map(|only| only.check).collect()
    }
    /// What GitHub fills in for the inputs that it uses, where it is started by hand and nobody gives
    /// them: `NAME: VALUE`.
    pub fn filled(&self) -> Vec<String> {
        let inputs = self
            .trigger("workflow_dispatch")
            .and_then(|how| how.get("inputs"));
        let inputs = inputs.map_or(&[][..], Yaml::entries).iter();
        let lines = self.naming(&["inputs."]);
        let used = |name: &str| {
            let mut uses = lines
                .iter()
                .flat_map(|(_, line)| line.split("inputs.").skip(1));
            let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
            uses.any(|rest| {
                rest.strip_prefix(name)
                    .is_some_and(|r| !r.starts_with(word))
            })
        };
        let filled = inputs.filter_map(|(name, input)| {
            let value = input.get("default")?.text()?;
            let there = !matches!(value, "" | "false") && used(name);
            there.then(|| format!("{name}: {value}"))
        });
        filled.collect()
    }
    /// The jobs that a batch can have and that are not about the pull request.
    pub fn tests(&self) -> Vec<String> {
        self.each_job(self.batch(), &|w, id, job| match w.called(job) {
            Some(_) => None,
            None => Some(w.looks(id, job) != About::Pull),
        })
    }
    /// Whether `said` in `pr-checks` stands for its job `shown`, whatever the expressions in that name
    /// come to.
    pub fn goes_with(&self, said: &str, shown: &str) -> bool {
        // So only a `*` can stand for these.
        stands_for(said, &self.file, &in_general(shown).replace('*', "\0"))
    }
    /// Whether `said` stands for a job that a pull request into `branch` can have.
    pub fn has_check(&self, said: &str, branch: &str) -> bool {
        let is = |w: &Self, _: &str, job: &Yaml| w.called(job).is_none().then_some(true);
        let pulls = self.pulls(branch).into_iter();
        let mut jobs = pulls.flat_map(|event| self.each_job(event, &is));
        self.reports(said).is_some() || jobs.any(|shown| self.goes_with(said, &shown))
    }
    /// Whether `said` stands for any of its jobs, whatever starts it.
    pub fn knows(&self, said: &str) -> bool {
        let goes = |(id, job): &(String, Yaml)| {
            let called = self.called(job);
            let front = front(id, job);
            let inner = |w: &Self| {
                let mut names = w.job_names();
                names.any(|name| self.goes_with(said, &format!("{front}{name}")))
            };
            self.goes_with(said, shown(id, job)) || called.is_some_and(inner)
        };
        self.reports(said).is_some() || self.jobs().iter().any(goes)
    }
    /// The names its jobs go by.
    pub fn job_names(&self) -> impl Iterator<Item = &str> {
        self.jobs().iter().map(|(id, job)| shown(id, job))
    }
    /// Whether some of it only runs where a push to `branch` landed, and not for a pull request: a
    /// deployment, say.
    pub fn follows_a_push(&self, branch: &str) -> bool {
        self.does_more(Event::Push(branch), Event::Pull(branch))
    }
    fn does_more(&self, push: Event, pull: Event) -> bool {
        let more = |part: &Yaml| {
            let used = part
                .uses()
                .into_iter()
                .filter_map(|path| self.uses.get(path));
            part.only_for(push, pull) || { used }.any(|used| {
                used.inside_all(part, &[push, pull], |w, both| w.does_more(both[0], both[1]))
            })
        };
        if let Some(action) = self.doc.get("runs") {
            return more(action);
        }
        let (pushed, pulled) = (self.running(push), self.running(pull));
        self.jobs().iter().any(|(id, job)| {
            let (pushed, pulled) = (pushed[id.as_str()], pulled[id.as_str()]);
            // For some pull requests alone, where someone asks for it, say.
            let asked = pushed == Some(true) && pulled.is_none();
            let here = job.get("environment").is_some() || pulled == Some(false) || asked;
            let matrix = job.get("strategy").and_then(|s| s.get("matrix"));
            let wider = matrix.is_some_and(|m| m.more_for(push, pull));
            pushed != Some(false) && (here || wider || more(job))
        })
    }
    /// The jobs that name no permissions, where others do and nothing is said for all of them.
    pub fn silent_jobs(&self) -> Vec<&str> {
        let silent = |job: &Yaml| job.get("permissions").is_none();
        let jobs = self.jobs().iter();
        if !silent(&self.doc) || jobs.clone().all(|(_, job)| silent(job)) {
            return vec![];
        }
        let jobs = jobs.filter(|(_, job)| silent(job));
        jobs.map(|(id, job)| shown(id, job)).collect()
    }
    /// What a job that names no permissions may write where lit's workflow calls this one, and not for
    /// a pull request: there it has all that the others ask for. `writes`: as `permissions` has it.
    pub fn lends(&self, writes: bool) -> Vec<String> {
        if self.silent_jobs().is_empty() {
            return vec![];
        }
        let all = self.permissions(writes).unwrap_or_default().into_iter();
        let lent = all.filter_map(|(scope, level)| match level.as_str() {
            "" => (scope == "write-all" && !writes).then_some(scope),
            "write" if !writes || !RIGHTS.contains(&scope.as_str()) => {
                Some(format!("{scope}: write"))
            }
            _ => None,
        });
        lent.collect()
    }
    /// Says at its top that a job that names no permissions only reads, as it does where the token of
    /// a workflow may do no more. False where lit cannot tell where that goes.
    pub fn only_reads(&mut self) -> bool {
        let mut lines: Vec<_> = self.text.split_inclusive('\n').map(str::to_owned).collect();
        let jobs = |line: &String| {
            let named = key(line.trim_end()).is_some_and(|(name, _)| name == "jobs");
            named && !line.starts_with(' ')
        };
        let Some(at) = lines.iter().position(jobs) else {
            return false;
        };
        let end = if lines[at].ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        // What is said of the jobs stays with them.
        let above = lines[..at].iter().rev();
        let above = above.take_while(|line| line.starts_with('#')).count();
        let rights = ["permissions:", "  contents: read", "  packages: read", ""];
        let rights = rights.iter().map(|line| format!("{line}{end}"));
        lines.splice(at - above..at - above, rights);
        let text = lines.concat();
        let others = |doc: &Yaml| -> Vec<(String, Yaml)> {
            let entries = doc.entries().iter();
            entries
                .filter(|(k, _)| k != "permissions")
                .cloned()
                .collect()
        };
        let made = Yaml::read(&text);
        let said = made.get("permissions").map_or(0, |p| p.entries().len());
        if self.doc.get("permissions").is_some() || said != 2 || others(&made) != others(&self.doc)
        {
            return false;
        }
        self.rewrite(text);
        true
    }
    /// The permissions that whoever calls it has to grant: the widest its jobs ask for of each, or
    /// None if it names none. A kind without a level is `read-all` or `write-all`. `writes`: a job
    /// that names none may write here.
    pub fn permissions(&self, writes: bool) -> Option<Vec<(String, String)>> {
        let jobs = self.jobs().iter().map(|(_, job)| job);
        let asked = jobs.chain([&self.doc]);
        let asked: Vec<_> = asked.filter_map(|a| a.get("permissions")).collect();
        if asked.is_empty() {
            return None;
        }
        let mut found = BTreeMap::from([("contents", "read")]);
        // As it happens, `none`, `read` and `write` are in order.
        let mut widen = |scope, level| {
            let had = found.entry(scope).or_insert(level);
            *had = level.max(*had);
        };
        if !self.silent_jobs().is_empty() {
            widen("packages", "read");
            for scope in RIGHTS.iter().filter(|_| writes) {
                widen(scope, "write");
            }
        }
        for (scope, level) in asked.iter().flat_map(|a| a.entries()) {
            widen(scope, level.text().unwrap_or("none"));
        }
        let all = asked.iter().filter_map(|a| a.text()).max();
        if let Some(all) = all {
            // GitHub has no way to write that some may be written and all the others read.
            let some = found.values().any(|level| *level == "write");
            let all = if some { "write-all" } else { all };
            return Some(vec![(all.to_owned(), String::new())]);
        }
        let found = found.into_iter().filter(|(_, level)| *level != "none");
        Some(found.map(|(s, l)| (s.to_owned(), l.to_owned())).collect())
    }
    /// The concurrency groups of the workflow, and of its jobs that may run for a batch.
    pub fn groups(&self) -> Vec<Group<'_>> {
        let runs = self.running(Event::Batch);
        let jobs = self.jobs().iter().map(|(id, job)| (job, runs[id.as_str()]));
        let parts = jobs.chain([(&self.doc, Some(true))]);
        parts
            .filter(|(_, runs)| *runs != Some(false))
            .filter_map(|(part, runs)| Group::read(part, runs))
            .collect()
    }
    /// Puts `name` in front of `github.workflow` in its concurrency groups. A batch calls several
    /// workflows from one, and that is the one it stands for in all of them. It stays, since others
    /// may call this one too and must not get in the way of its own runs.
    pub fn name_groups(&mut self, name: &str) -> bool {
        self.edit_groups(
            |_| true,
            |inner| (inner == "github.workflow").then(|| format!("{name}-${{{{ {inner} }}}}")),
        )
    }
    /// Gives each batch concurrency groups of its own where part of their names comes to nothing in
    /// all of them, such as the number of a pull request: there it takes its branch. For a pull
    /// request nothing changes.
    pub fn part_groups(&mut self) -> bool {
        let shared = |group: &Group| !own_group(&group.here);
        self.edit_groups(shared, |inner| {
            let nothing = in_batch(&format!("${{{{ {inner} }}}}")).is_empty();
            nothing.then(|| format!("${{{{ {inner} || github.ref }}}}"))
        })
    }
    /// Has `edit` put something else for the expressions in the names of the groups that are `meant`.
    fn edit_groups(
        &mut self,
        meant: impl Fn(&Group) -> bool,
        edit: impl Fn(&str) -> Option<String>,
    ) -> bool {
        let groups = self.groups().into_iter().filter(meant);
        let groups: Vec<_> = groups.map(|group| group.said.to_owned()).collect();
        let mut any = false;
        let lines = self.text.split_inclusive('\n').map(|line| {
            let read = Yaml::read(line);
            let how = read.get("concurrency").unwrap_or(&read);
            let said = how.text().or_else(|| how.get("group")?.text());
            if !said.is_some_and(|said| groups.iter().any(|group| group == said)) {
                return line.to_owned();
            }
            let mut parts = line.split("${{");
            let mut out = parts.next().unwrap_or_default().to_owned();
            for part in parts {
                let (inner, after) = part.split_once("}}").unwrap_or((part, ""));
                match edit(inner.trim()) {
                    Some(new) => {
                        any = true;
                        out = out + &new + after;
                    }
                    None => out = out + "${{" + part,
                }
            }
            out
        });
        let text: String = lines.collect();
        if any {
            self.rewrite(text);
        }
        any
    }
    /// The events that start it, but for a clock, someone by hand and another workflow that calls it.
    pub fn starts(&self) -> Vec<String> {
        let events = self.on.iter().map(|(name, _)| name.clone());
        let by_hand = ["workflow_dispatch", "workflow_call", "schedule"];
        events
            .filter(|name| !by_hand.contains(&name.as_str()))
            .collect()
    }
    /// Whether it makes a difference to `line` that it is lit that starts the workflow with `event`,
    /// and not a person. A script may well ask for that.
    pub fn minds(line: &str, event: Event) -> bool {
        let line = line.strip_prefix("if:").unwrap_or(line);
        let line = line.replace("${{", "").replace("}}", "");
        let mut parts = line.split("&&").flat_map(|part| part.split("||"));
        parts.any(|part| {
            let mut part = part.trim();
            let count = |part: &str, sign: char| part.matches(sign).count();
            // Of a condition that goes on elsewhere, only a part of the brackets is here.
            while let Some(rest) = part
                .strip_prefix('(')
                .filter(|_| count(part, '(') > count(part, ')'))
            {
                part = rest.trim_start();
            }
            while let Some(rest) = part
                .strip_suffix(')')
                .filter(|_| count(part, ')') > count(part, '('))
            {
                part = rest.trim_end();
            }
            part.contains("GITHUB_") || minds(part, event)
        })
    }
    /// Those of `lines` where it makes a difference which of the events starts the workflow.
    pub fn telling<'a>(
        lines: Vec<(usize, &'a str)>,
        events: &[(Event, Event)],
    ) -> Vec<(usize, &'a str)> {
        let differs = |line: &str| {
            let line = Yaml::read(line.strip_prefix("- ").unwrap_or(line));
            let Some(when) = line.get("if").and_then(Yaml::text) else {
                return true;
            };
            let open = when.is_empty() || when.starts_with(['|', '>']);
            let mut both = events
                .iter()
                .map(|(a, b)| (holds(when, *a), holds(when, *b)));
            open || both.any(|(a, b)| a.is_none() || a != b)
        };
        lines
            .into_iter()
            .filter(|(_, line)| differs(line))
            .collect()
    }
    /// The lines, with their numbers, that name one of `words` outside a comment.
    pub fn naming(&self, words: &[&str]) -> Vec<(usize, &str)> {
        let lines = self.text.lines().enumerate();
        lines
            .filter(|(_, l)| {
                let code = code(l);
                words.iter().any(|w| code.contains(w))
            })
            .map(|(i, l)| (i + 1, l.trim()))
            .collect()
    }
    /// Gives it one more trigger. False where lit cannot tell how.
    pub fn add_trigger(&mut self, trigger: &str) -> bool {
        let Some(text) = with_trigger(&self.text, trigger) else {
            return false;
        };
        self.rewrite(text);
        true
    }
}
/// `first` and the `others`, each file once.
fn once<'a>(first: &'a Workflow, others: impl Iterator<Item = &'a Workflow>) -> Vec<&'a Workflow> {
    let mut all = vec![first];
    for w in others {
        if all.iter().all(|known| known.file != w.file) {
            all.push(w);
        }
    }
    all
}
/// The name of the artifact that the step `how` uploads where `event` starts it, unless it puts it
/// in the place of the one before.
fn uploads(how: &Yaml, event: Event) -> Option<String> {
    let with = how.get("with");
    let word = |key: &str| with.and_then(|w| w.get(key)?.text());
    let uses = how.get("uses")?.text()?;
    if !uses.starts_with("actions/upload-artifact@") || word("overwrite") == Some("true") {
        return None;
    }
    // Without an archive it goes by the name of the file.
    let name = match word("archive") {
        Some("false") => word("path")?.trim().rsplit('/').next()?,
        _ => word("name").unwrap_or("artifact"),
    };
    Some(comes_to(name, event))
}
/// Stands between the name of a job and those of the jobs in the workflow that it calls.
const WITHIN: &str = " / ";
/// What is left of the name of a check for a job in the workflow that the job `shown` calls.
fn within<'a>(shown: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> {
    let cuts = name.match_indices(WITHIN);
    let cuts = cuts.filter(move |(at, _)| goes_by(shown, &name[..*at]));
    cuts.map(|(at, sign)| &name[at + sign.len()..])
}
/// The name GitHub shows for a job, apart from what it adds itself.
fn shown<'a>(id: &'a str, job: &'a Yaml) -> &'a str {
    job.get("name").and_then(Yaml::text).unwrap_or(id)
}
/// What stands in front of the names of the jobs in the workflow that this one calls.
fn front(id: &str, job: &Yaml) -> String {
    let shown = shown(id, job);
    let matrix = job.get("strategy").and_then(|s| s.get("matrix"));
    // GitHub adds its values to a name that has none.
    match matrix.is_some() && !shown.contains("${{") {
        true => format!("{shown} (${{{{ matrix }}}}){WITHIN}"),
        false => format!("{shown}{WITHIN}"),
    }
}
/// The name `shown` for `pr-checks`, where `*` stands for whatever an expression comes to.
pub fn in_general(shown: &str) -> String {
    let mut parts = shown.split("${{");
    let first = parts.next().unwrap_or_default().to_owned();
    parts.fold(first, |all, part| {
        let star = if all.ends_with('*') { "" } else { "*" };
        all + star + part.split_once("}}").map_or("", |(_, after)| after)
    })
}
/// Whether `said` in `pr-checks` stands for the check `name` of the workflow `file`, which is empty
/// where it is of none: for the job of that name, with what a matrix makes of it and all of the
/// workflow that it calls. One of that name further inside is another, and can well be a test.
/// `ci.yml/NAME` is that of one workflow alone, and `*` stands for anything.
pub fn stands_for(said: &str, file: &str, name: &str) -> bool {
    let of_one = said.split_once('/').filter(|(of, _)| *of == file);
    means(said, name) || of_one.is_some_and(|(_, said)| means(said, name))
}
fn means(said: &str, name: &str) -> bool {
    let Some((start, more)) = said.split_once('*') else {
        let rest = name.strip_prefix(said);
        return rest.is_some_and(|r| r.is_empty() || r.starts_with(WITHIN) || r.starts_with(" ("));
    };
    name.strip_prefix(start).is_some_and(|rest| {
        let mut ends = rest.char_indices().map(|(at, _)| at).chain([rest.len()]);
        ends.any(|at| means(more, &rest[at..]))
    })
}
/// Whether the name of a job says nothing about what it reports.
fn all_open(shown: &str) -> bool {
    shown.starts_with("${{") && shown.ends_with("}}")
}
/// Whether the check `name` of the job `shown` has nothing behind it but what a matrix adds: the
/// names of jobs in a workflow that is called come after a slash.
fn alone(shown: &str, name: &str) -> bool {
    let slashes = |s: &str| s.split(" (").next().unwrap_or(s).matches(WITHIN).count();
    slashes(name) <= slashes(shown)
}
/// Whether a job called `shown` in its workflow can report the check `name`: an expression in it can
/// stand for anything, and GitHub adds the values of a matrix and the names of jobs it calls.
pub fn goes_by(shown: &str, name: &str) -> bool {
    let parts = shown.split("${{");
    let mut parts = parts.map(|p| p.split_once("}}").map_or(p, |(_, after)| after));
    let Some(mut rest) = parts.next().and_then(|start| name.strip_prefix(start)) else {
        return false;
    };
    let mut open = false;
    for part in parts {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
        open = part.is_empty();
    }
    let more = rest.is_empty() || rest.starts_with(" (") || rest.starts_with(WITHIN);
    !all_open(shown) && (open || more)
}
/// Whether a job that shows as `shown` where it is skipped can be the one that goes by `name` where it
/// runs. GitHub shows it once then, under its name as the workflow has it.
pub fn stood_for(shown: &str, name: &str) -> bool {
    all_open(shown) || goes_by(shown, name)
}
/// Whether a job does nothing but say something. What only watches over its runner does not count.
fn talks(job: &Yaml) -> bool {
    let says = |step: &Yaml| {
        let run = step.get("run").and_then(Yaml::text);
        let uses = step.get("uses").and_then(Yaml::text);
        run.is_some_and(|run| run.lines().all(only_says))
            || uses.is_some_and(|action| action.starts_with("step-security/harden-runner@"))
    };
    match job.get("steps") {
        Some(Yaml::List(steps)) => steps.iter().all(says),
        _ => false,
    }
}
/// Whether a line of a script does nothing but say something.
fn only_says(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || matches!(line, "true" | ":" | "exit 0") {
        return true;
    }
    let mut quote = None;
    let more = line.contains("$(")
        || line.chars().any(|c| match quote {
            Some(open) => {
                quote = quote.filter(|_| c != open);
                c == '`'
            }
            None if matches!(c, '"' | '\'') => {
                quote = Some(c);
                false
            }
            None => matches!(c, ';' | '|' | '&' | '`' | '<'),
        });
    let says = matches!(line.split(' ').next(), Some("echo" | "printf"));
    says && !more
}
/// Whether a script does something else for some branch or event.
fn asks_where(script: &str) -> bool {
    let names = [
        "GITHUB_REF",
        "GITHUB_EVENT_NAME",
        "github.ref",
        "github.event_name",
    ];
    let asks = |word| matches!(word, "if" | "elif" | "case" | "[" | "[[" | "((");
    let mut lines = script.lines();
    lines.any(|line| {
        names.iter().any(|name| line.contains(name)) && line.split_whitespace().any(asks)
    })
}
/// Where in the repository itself `uses: path` points: at what is checked out, or at the commit that
/// runs (`$/`).
pub fn local(path: &str) -> Option<&str> {
    path.strip_prefix("./").or_else(|| path.strip_prefix("$/"))
}
/// What stands in a job that looks at the code. The builders of Docker fetch it themselves.
const CODE: [&str; 7] = [
    "checkout",
    "git clone",
    "gh repo clone",
    "git fetch",
    "docker/build-push-action",
    "docker/bake-action",
    "setup-homebrew",
];
/// What only a job asks for that is about the pull request itself. Its number and its branch are no
/// sign of that: many put them in the name of what they build.
const ASKS: [&str; 12] = [
    "pull_request.title",
    "pull_request.body",
    "pull_request.labels",
    "pull_request.milestone",
    "pull_request.user",
    "pull_request.author_association",
    "pull_request.commits",
    "pull_request.comments",
    "context.payload",
    "context.issue",
    "rest.issues.",
    "gh pr ",
];
/// What stands in the names of the actions for that.
const ACTIONS: [&str; 10] = [
    "title",
    "label",
    "pull-request",
    "comment",
    "commit-message",
    "conventional-commit",
    "commitlint",
    "assign",
    "dco",
    "cla-assistant",
];
fn triggers(doc: &Yaml) -> Vec<(String, Yaml)> {
    match doc.get("on") {
        Some(Yaml::Map(entries)) => entries.clone(),
        Some(on) => {
            let names = on.words().into_iter();
            names.map(|n| (n.to_owned(), Yaml::Nothing)).collect()
        }
        None => vec![],
    }
}
/// Whether `patterns` let `name` through. A later one with `!` in front takes out what fits it.
fn among(patterns: &[&str], name: &str) -> bool {
    let decides = |p: &&&str| matches(p.strip_prefix('!').unwrap_or(p), name);
    let last = patterns.iter().rev().find(decides);
    last.is_some_and(|p| !p.starts_with('!'))
}
/// One sign of GitHub's patterns for branches: a set of characters, given as ranges, or `*` and `**`.
enum Sign {
    One(Vec<(char, char)>),
    Part,
    All,
}
/// Whether one of GitHub's patterns for branches fits `name`.
fn matches(pattern: &str, name: &str) -> bool {
    let mut signs = Vec::new();
    let mut rest = pattern.chars().peekable();
    while let Some(c) = rest.next() {
        let sign = match c {
            '*' if rest.next_if_eq(&'*').is_some() => Sign::All,
            '*' => Sign::Part,
            '[' => {
                let mut set = Vec::new();
                while let Some(from) = rest.next().filter(|c| *c != ']') {
                    let to = rest.next_if_eq(&'-').and_then(|_| rest.next());
                    set.push((from, to.unwrap_or(from)));
                }
                Sign::One(set)
            }
            '\\' => {
                let c = rest.next().unwrap_or(c);
                Sign::One(vec![(c, c)])
            }
            c => Sign::One(vec![(c, c)]),
        };
        // How often it can stand there.
        let often = match (&sign, rest.next_if(|c| matches!(c, '?' | '+'))) {
            (Sign::One(_), None) => (1, 1),
            (Sign::One(_), Some('?')) => (0, 1),
            (Sign::One(_), _) => (1, usize::MAX),
            _ => (0, usize::MAX),
        };
        signs.push((sign, often));
    }
    fits(&signs, &name.chars().collect::<Vec<_>>())
}
fn fits(signs: &[(Sign, (usize, usize))], name: &[char]) -> bool {
    let Some(((sign, (least, most)), rest)) = signs.split_first() else {
        return name.is_empty();
    };
    let takes = |c: &&char| match sign {
        Sign::One(set) => set.iter().any(|(from, to)| (from..=to).contains(c)),
        Sign::Part => **c != '/',
        Sign::All => true,
    };
    let most = name.iter().take_while(takes).count().min(*most);
    (*least..=most).any(|n| fits(rest, &name[n..]))
}
/// `name` as a pattern that fits it alone.
pub fn literally(name: &str) -> String {
    let special = |c| matches!(c, '\\' | '*' | '+' | '?' | '[' | ']' | '!');
    let escaped = |c| special(c).then_some('\\').into_iter().chain([c]);
    name.chars().flat_map(escaped).collect()
}
fn with_trigger(text: &str, trigger: &str) -> Option<String> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let on = |l: &String| {
        let line = l.trim_end().trim_start_matches(MARK);
        key(line).is_some_and(|(name, _)| name == "on")
    };
    let mut at = lines.iter().position(on)?;
    let end = if lines[at].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut line = lines[at].trim_end().to_owned();
    let (_, rest) = key(&line)?;
    let mut start = line.len() - rest.trim_start().len();
    if code(rest).trim().is_empty() {
        let says = |l: &String| !l.trim().is_empty() && !l.trim().starts_with('#');
        at += 1 + lines[at + 1..].iter().position(says)?;
        line = lines[at].trim_end().to_owned();
        let bare = line.trim_start_matches(' ');
        start = line.len() - bare.len();
        let pad = &line[..start];
        if item(bare).is_some() {
            lines.insert(at, format!("{pad}- {trigger}{end}"));
            start = usize::MAX;
        } else if pad.is_empty() {
            return None;
        } else if key(bare).is_some() {
            lines.insert(at, format!("{pad}{trigger}:{end}"));
            start = usize::MAX;
        }
    }
    if start < line.len() {
        // The value stands on this line.
        let value = code(&line[start..]).trim_end();
        let note = &line[start + value.len()..];
        let inner = |value: &str| {
            let inner = value[1..value.len() - 1].trim().trim_end_matches(',');
            match inner {
                "" => String::new(),
                inner => format!("{inner}, "),
            }
        };
        let made = match (value.chars().next()?, value.chars().last()?) {
            ('*' | '&' | '!', _) => return None,
            ('[', ']') => format!("[{}{trigger}]", inner(value)),
            ('{', '}') => format!("{{{}{trigger}: {{}}}}", inner(value)),
            _ => format!("[{value}, {trigger}]"),
        };
        lines[at] = format!("{}{made}{note}{end}", &line[..start]);
    }
    let made = lines.concat();
    // It must read back as the same workflow with that one trigger more.
    let (before, after) = (Yaml::read(text), Yaml::read(&made));
    let others = |doc: &Yaml| -> Vec<(String, Yaml)> {
        let entries = doc.entries().iter();
        entries.filter(|(k, _)| k != "on").cloned().collect()
    };
    let mut on = triggers(&after);
    let new = on.iter().position(|(name, _)| name == trigger)?;
    on.remove(new);
    (on == triggers(&before) && !on.is_empty() && others(&after) == others(&before)).then_some(made)
}

#[cfg(test)]
mod tests {
    use super::*;
    const CI: &str = r##"
# The tests.
name: "Unit tests"   # shown on pull requests
on:
  # every one
  push:
    branches: [main, 'release/**']
  pull_request:
    types:
    - opened # zizmor: ignore[some-rule]
    - synchronize
permissions:
  contents: read
concurrency:
  group: ${{ github.workflow }}-${{ github.ref }}
  cancel-in-progress: true
jobs:
  test:
    runs-on: ubuntu-latest
    permissions: {contents: read, checks: write}
    steps:
      - uses: actions/checkout@v5
        with: {fetch-depth: 0}
      - name: Say "a: b" # not a key
        run: |
          echo "on: nothing"

          jobs: none
      - if: github.event_name == 'pull_request'
        run: ./test "#1" #2
  lint:
    concurrency: lint
"##;
    fn read(text: &str) -> Workflow {
        Workflow::read("ci.yml", text.to_owned())
    }
    #[test]
    fn a_workflow_reads_as_github_reads_it() {
        let ci = read(CI);
        assert_eq!(ci.name, "Unit tests");
        assert!(ci.has("push") && ci.has("pull_request") && !ci.has("workflow_call"));
        assert_eq!(
            ci.filter("pull_request", "types"),
            ["opened", "synchronize"]
        );
        let group = "${{ github.workflow }}-${{ github.ref }}";
        let groups = ci.groups();
        let told: Vec<_> = groups.iter().map(|g| (g.said, g.cancels)).collect();
        assert_eq!(told, [("lint", Some(false)), (group, Some(true))]);
        let asked = |scope: &str, level: &str| (scope.to_owned(), level.to_owned());
        assert_eq!(
            ci.permissions(true).unwrap(),
            [asked("checks", "write"), asked("contents", "read")]
        );
        let steps = ci.doc.get("jobs").unwrap().get("test").unwrap();
        let Some(Yaml::List(steps)) = steps.get("steps") else {
            panic!("{steps:?}")
        };
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[1].get("name").unwrap().text(), Some("Say \"a: b\""));
        let run = steps[1].get("run").unwrap().text().unwrap();
        assert!(run.contains("jobs: none"), "{run}");
        assert_eq!(steps[2].get("run").unwrap().text(), Some("./test \"#1\""));
        assert_eq!(
            ci.naming(&["github.event_name"]),
            [(29, "- if: github.event_name == 'pull_request'")]
        );
        assert_eq!(ci.reports("test"), Some(About::Code));
        assert_eq!(ci.reports("test (ubuntu, 3)"), Some(About::Code));
        assert_eq!(ci.reports("lint"), Some(About::Unsaid));
        assert_eq!(ci.reports("tests"), None);
        assert!(ci.about() == About::Code && !ci.needs_input("push"));
        // One without a name goes by its path, and one that cannot be read starts nothing.
        assert_eq!(read("on: push").name, ".github/workflows/ci.yml");
        assert!(!read("nonsense\n  - [").has("push"));
        assert_eq!(
            read("name: x\non: push\njobs: {}\n").permissions(false),
            None
        );
        // What stands before the first line, and names written in other ways.
        for (text, name) in [
            ("\u{feff}name: CI\non: push\n", "CI"),
            ("%YAML 1.2\n--- # one\nname: CI\non: push\n", "CI"),
            (r#"name: "\u2705 \x43I \"a\\b\"""#, "\u{2705} CI \"a\\b\""),
            ("name: >-\n  Long\n  name\non: push\n", "Long name"),
            ("name: |\n  CI\non: push\n", "CI"),
            ("name: 'It''s CI'\n", "It's CI"),
        ] {
            assert_eq!(read(text).name, name, "{text}");
        }
    }
    #[test]
    fn a_job_that_only_says_something_does_nothing() {
        for (steps, idle) in [
            ("[{run: echo No tests for documents}]", true),
            (
                "[{run: 'echo \"Nothing to do; only docs & notes\"'}, {run: exit 0}]",
                true,
            ),
            (
                "[{run: \"# nothing\\ntrue\\n\\necho 'done' >> $GITHUB_STEP_SUMMARY\"}]",
                true,
            ),
            ("[{run: make test}]", false),
            (
                "[{uses: step-security/harden-runner@v2}, {run: echo NOOP}]",
                true,
            ),
            ("[{run: echo start && make test}]", false),
            ("[{run: 'echo $(make test)'}]", false),
            ("[{run: 'echo \"`make test`\"'}]", false),
            ("[{run: \"echo one\\nmake test\"}]", false),
            ("[{run: echoes}]", false),
            ("[{uses: actions/checkout@v5}, {run: echo one}]", false),
        ] {
            let w = read(&format!(
                "on: push\njobs:\n  test:\n    steps: {steps}\n  other: {{}}\n"
            ));
            assert_eq!(w.idle("test"), idle, "{steps}");
            assert_eq!(w.idle("test (linux)"), idle, "{steps}");
            assert!(!w.idle("other") && !w.idle("tests"));
        }
        // Several can report one name.
        let two = "jobs:\n  a: {name: test, steps: [{run: echo}]}\n  b: {name: test, steps: [{run: make}]}\n";
        assert!(!read(two).idle("test"));
        assert!(!read("jobs:\n  test: {uses: ./.github/workflows/x.yml}\n").idle("test"));
    }
    #[test]
    fn a_job_reports_the_checks_that_go_by_its_name() {
        for (shown, name, fits) in [
            ("Test", "Test", true),
            ("Test", "Test (linux, 3.12)", true),
            ("Test", "Test / unit", true),
            ("Test", "Tests", false),
            ("Test ${{ matrix.os }}", "Test linux", true),
            (
                "Test ${{ matrix.os }} on ${{ matrix.v }}",
                "Test linux on 3",
                true,
            ),
            ("Test ${{ matrix.os }}", "Lint linux", false),
            ("${{ matrix.os }} tests", "linux tests", true),
            ("${{ matrix.os }} tests", "linux", false),
            ("${{ matrix.name }}", "anything", false),
        ] {
            assert_eq!(goes_by(shown, name), fits, "{shown} {name}");
        }
        let w = read(
            "on: pull_request\njobs:
  title:
    name: Title
    if: github.event_name == 'pull_request'
    steps: [{uses: amannn/action-semantic-pull-request@v6}]
  deps:
    if: ${{ github.event_name == 'pull_request' }}
    steps: [{uses: actions/checkout@v5}, {uses: actions/dependency-review-action@v4}]
  lint:
    if: github.event_name == 'pull_request'
    steps: [{uses: actions/checkout@v5}]
  all:
    if: always()
    needs: [lint]
",
        );
        // `all` still runs for a batch.
        let only = w.pulls_only("main").into_iter();
        let only: Vec<_> = only.map(|only| (only.check, only.about)).collect();
        let told = [
            ("Title", About::Pull),
            ("deps", About::Pull),
            ("lint", About::Code),
        ];
        assert_eq!(only, told.map(|(check, about)| (check.to_owned(), about)));
        assert!(w.tests().contains(&"all".to_owned()));
        assert!(!w.tests().contains(&"lint".to_owned()));
        let all = Waiting {
            check: "all".into(),
            file: "ci.yml".into(),
            runs: Some(true),
            notices: true,
        };
        assert_eq!(w.waiting("lint"), [all]);
        assert!(w.waiting("Title").is_empty());
        assert_eq!(w.about(), About::Code);
    }
    #[test]
    fn what_a_job_looks_at_shows_in_what_it_uses() {
        use About::{Code, Pull, Unsaid};
        for (job, looks) in [
            ("steps: [{uses: actions/checkout@v5}]", Code),
            ("steps: [{uses: docker/build-push-action@v6, with: {tags: 'x:${{ github.event.number }}'}}]", Code),
            ("steps: [{run: git clone $URL}]", Code),
            ("needs: [test], steps: [{run: exit 0}]", Code),
            ("uses: some/where/.github/workflows/x.yml@v1", Code),
            // It fetches the code and reads the labels.
            ("steps: [{uses: actions/checkout@v5}, {if: \"contains(github.event.pull_request.labels.*.name, 'x')\"}]", Code),
            ("steps: [{if: \"contains(github.event.pull_request.labels.*.name, 'x')\", run: exit 1}]", Pull),
            ("env: {TITLE: '${{ github.event.pull_request.title }}'}, steps: [{run: check}]", Pull),
            ("steps: [{run: gh pr view $N --json body}]", Pull),
            ("steps: [{run: gh pr checkout $N}]", Code),
            ("steps: [{uses: actions/labeler@v6}]", Pull),
            ("steps: [{uses: actions/checkout@v5}, {uses: actions/dependency-review-action@v4}]", Pull),
            // It does more than that.
            ("steps: [{uses: actions/checkout@v5}, {uses: actions/dependency-review-action@v4}, {run: cargo test}]", Code),
            // Its number is part of the name of what is built, and a label only lets it run.
            ("steps: [{run: 'curl https://ci.example/${{ github.event.number }}'}]", Unsaid),
            ("if: \"!contains(github.event.pull_request.labels.*.name, 'x')\", steps: [{run: start}]", Unsaid),
            ("steps: [{uses: some/title@v1}]", Pull),
            ("steps: [{uses: some/check@title}]", Unsaid),
        ] {
            let w = read(&format!("on: pull_request\njobs: {{a: {{{job}}}}}\n"));
            assert_eq!(w.about(), looks, "{job}");
            assert_eq!(w.unsaid().len(), usize::from(looks == Unsaid), "{job}");
            assert_eq!(w.pulls_too().len(), usize::from(looks == Pull), "{job}");
        }
        // One that finds out what the others have to do is part of what they do.
        let ci = "on: pull_request
jobs:
  labels: {steps: [{run: gh pr view}]}
  title: {steps: [{uses: some/title@v1}]}
  first: {needs: labels, steps: [{run: ./plan}]}
  plan: {needs: first, steps: [{run: ./plan}]}
  test: {needs: [plan], steps: [{uses: actions/checkout@v5}]}
  alone: {steps: [{run: ./ask}]}
  runner: {uses: ./.github/workflows/runner.yml}
  build: {needs: runner, uses: ./.github/workflows/build.yml}
  all: {needs: [test, alone, build, title], if: always(), steps: [{run: ./look}]}
";
        let runner = "jobs:\n  pick: {steps: [{run: ./pick}]}\n";
        let build = "jobs:\n  make: {steps: [{uses: actions/checkout@v5}]}\n  tell: {steps: [{run: ./tell}]}\n";
        let files = [("ci.yml", ci), ("runner.yml", runner), ("build.yml", build)];
        let w = knowing(&files, "ci.yml");
        assert_eq!(w.unsaid(), ["alone", "build / tell"]);
        let of = |name: &str| w.reports(name);
        assert_eq!((of("first"), of("plan")), (Some(Code), Some(Code)));
        assert_eq!((of("alone"), of("all")), (Some(Unsaid), Some(Code)));
        assert_eq!(of("runner / pick"), Some(Code));
        assert_eq!(of("build / tell"), Some(Unsaid));
        assert_eq!((of("labels"), of("title")), (Some(Code), Some(Pull)));
        let (labels, title) = (("labels".to_owned(), true), ("title".to_owned(), false));
        assert_eq!(w.pulls_too(), [labels, title]);
    }
    #[test]
    fn what_githubs_own_queue_runs_is_told_from_the_rest() {
        let ci = "on: [pull_request, merge_group]
jobs:
  unit: {steps: []}
  e2e: {if: github.event_name == 'merge_group', steps: []}
  both: {if: github.event_name != 'workflow_dispatch', steps: []}
  live: {if: github.event_name == 'push', steps: []}
  done: {needs: [unit, e2e], if: always()}
  last: {needs: [done], name: Last of all}
  more: {uses: ./.github/workflows/more.yml}
";
        let more = "jobs:
  slow: {if: \"startsWith(github.ref, 'refs/heads/gh-readonly-queue/')\", steps: []}
  gate: {needs: [slow], if: cancelled(), steps: []}
";
        let w = knowing(&[("ci.yml", ci), ("more.yml", more)], "ci.yml");
        let only = w.queue_only("main").into_iter().map(|o| (o.check, o.file));
        let only: Vec<_> = only.collect();
        let of = |check: &str, file: &str| (check.to_owned(), file.to_owned());
        assert_eq!(only, [of("e2e", "ci.yml"), of("more / slow", "more.yml")]);
        let waits = |check: &str, file: &str, runs| Waiting {
            check: check.to_owned(),
            file: file.to_owned(),
            runs: Some(runs),
            notices: true,
        };
        let both = ["done", "Last of all"].map(|check| waits(check, "ci.yml", true));
        assert_eq!(w.waiting("e2e"), both);
        let gate = waits("more / gate", "more.yml", false);
        assert_eq!(w.waiting("more / slow"), [gate]);
        // Without the trigger nothing in there starts for it.
        assert!(read(&ci.replace(", merge_group", ""))
            .queue_only("main")
            .is_empty());
    }
    #[test]
    fn what_a_batch_runs_otherwise_than_a_pull_request_shows_beforehand() {
        let ci = "on: [pull_request]
permissions: {contents: read}
jobs:
  build:
    continue-on-error: ${{ github.event_name != 'pull_request' }}
    steps:
      - uses: actions/checkout@v5
      - {uses: actions/upload-artifact@v6, with: {name: dist}}
      - {uses: actions/upload-artifact@v6, with: {name: 'dist-${{ matrix.os }}'}}
      - {uses: actions/upload-artifact@v6, with: {name: 'log-${{ github.workflow }}'}}
      - {uses: actions/upload-artifact@v6, with: {name: again, overwrite: true}}
      - {uses: actions/upload-artifact@v6, with: {name: page, archive: false}}
      - {uses: actions/upload-artifact@v6, if: github.event.number}
      - {uses: actions/upload-artifact@v6, if: failure()}
      - {uses: actions/upload-artifact@v6, if: steps.a.outputs.b}
  changes:
    steps: [{uses: dorny/paths-filter@v3}]
  seen:
    steps: [{uses: actions/checkout@v5, if: github.event_name != 'pull_request'}, {uses: dorny/paths-filter@v3}]
  live: {environment: staging, steps: []}
  old: {continue-on-error: true, steps: []}
  new: {continue-on-error: '${{ matrix.new }}', steps: []}
  cloud: {uses: ./.github/workflows/cloud.yml, if: vars.CLOUD}
";
        let cloud = "permissions: {id-token: write}
jobs:
  key: {steps: [{uses: tj-actions/changed-files@v47}]}
  none: {permissions: {contents: read}, steps: []}
";
        let w = knowing(&[("ci.yml", ci), ("cloud.yml", cloud)], "ci.yml");
        let same = |name: &str, sure| (name.to_owned(), sure);
        assert_eq!(
            w.uploads(),
            [
                same("dist", true),
                same("dist-<matrix.os>", true),
                same("log-lit", true),
                same("artifact", false)
            ]
        );
        assert_eq!(
            w.blind(),
            [
                ("changes".to_owned(), "ci.yml", true),
                ("cloud / key".to_owned(), "cloud.yml", false)
            ]
        );
        assert_eq!(w.excused("main"), [("build".to_owned(), "ci.yml", true)]);
        assert_eq!(w.signs_in(), ["live", "cloud / key"]);
        let release = read(
            "on:
  push: {branches: [main]}
  workflow_dispatch:
    inputs:
      ring: {default: lab}
      ring-two: {default: far}
      debug: {default: false}
      note: {default: none}
      name: {required: true}
jobs:
  a: {steps: [{run: \"ship ${{ inputs.ring }} ${{ inputs.debug }} ${{ inputs.name }}\"}]}
  live: {if: github.event_name == 'workflow_dispatch', steps: []}
",
        );
        assert_eq!(release.filled(), ["ring: lab"]);
        assert_eq!(release.landings_only("main"), ["live"]);
        assert!(release.pushes_only("main").is_empty());
    }
    /// `first` out of `all`, which know each other.
    fn knowing(all: &[(&str, &str)], first: &str) -> Workflow {
        let at = |path: &str| {
            let file = local(path)?.strip_prefix(".github/workflows/")?;
            let (file, text) = all.iter().find(|(name, _)| *name == file)?;
            Some(Workflow::read(file, (*text).to_owned()))
        };
        let mut w = at(&format!("./.github/workflows/{first}")).unwrap();
        w.follow(&at, &[]);
        w
    }
    #[test]
    fn what_runs_for_what_lands_is_not_about_a_pull_request() {
        let ci = "on: {push: {branches: [main]}, pull_request: {}}
jobs:
  test: {steps: [{run: ./test}, {run: gh pr comment, if: github.event_name == 'pull_request'}]}
  title: {if: github.event_name == 'pull_request', steps: [{run: gh pr view}]}
";
        let mut w = read(ci);
        let about = |w: &Workflow| (w.about(), w.unsaid().join(" "));
        assert_eq!(about(&w), (About::Pull, "".into()));
        w.know("v1");
        assert_eq!(about(&w), (About::Pull, "".into()));
        w.know("main");
        assert_eq!(about(&w), (About::Unsaid, "test".into()));
        let mut w = read(&ci.replace("push: {branches: [main]}", "merge_group: {}"));
        w.know("main");
        assert_eq!(about(&w), (About::Unsaid, "test".into()));
        // Or somebody says so.
        let mut w = read("on: pull_request\njobs: {test: {steps: [{run: gh pr view}]}}\n");
        w.know("main");
        assert_eq!(about(&w), (About::Pull, "".into()));
        w.trust();
        assert_eq!(about(&w), (About::Unsaid, "test".into()));
    }
    #[test]
    fn a_workflow_can_start_and_run_nothing() {
        let (landing, push) = (Event::Landing("main"), Event::Push("main"));
        let ship = "on: push\njobs:\n  a: {if: github.event_name == 'push'}\n  b: {needs: a}\n";
        let all = [
            ("ship.yml", ship),
            (
                "ci.yml",
                "on: push\njobs: {a: {uses: ./.github/workflows/ship.yml}}\n",
            ),
            (
                "both.yml",
                "on: push\njobs: {a: {uses: ./.github/workflows/ship.yml}, b: {if: vars.B}}\n",
            ),
        ];
        for (file, rests) in [("ship.yml", true), ("ci.yml", true), ("both.yml", false)] {
            let w = knowing(&all, file);
            assert_eq!((w.rests(landing), w.rests(push)), (rests, false), "{file}");
        }
    }
    #[test]
    fn a_job_that_names_no_permissions_can_be_kept_to_reading() {
        let ci = "on: pull_request\n\n# The tests.\njobs:\n  test: {steps: []}\n  ship: {permissions: {contents: write, id-token: write, checks: read}, steps: []}\n";
        let rights = "permissions:\n  contents: read\n  packages: read\n\n# The tests.";
        for end in ["\n", "\r\n"] {
            let mut w = read(&ci.replace('\n', end));
            assert_eq!(w.lends(false), ["contents: write", "id-token: write"]);
            assert_eq!(w.lends(true), ["id-token: write"]);
            assert!(w.only_reads());
            assert_eq!(
                w.text,
                ci.replace("# The tests.", rights).replace('\n', end)
            );
            assert!(w.lends(false).is_empty() && !w.only_reads());
        }
        // Where the jobs are not in lines of their own, lit leaves it as it is.
        let mut w = read("{on: push, jobs: {a: {}, b: {permissions: write-all}}}\n");
        assert_eq!(w.lends(false), ["write-all"]);
        assert!(!w.only_reads());
    }
    #[test]
    fn an_artifact_has_the_name_that_its_job_gives_it() {
        let build = "on: {workflow_call: {inputs: {target: {type: string}, os: {type: string, default: linux}}}}
jobs:
  build:
    steps:
      - {uses: actions/upload-artifact@v7, with: {name: 'app-${{ inputs.target }}-${{ inputs.os }}'}}
      - {uses: actions/upload-artifact@v7, with: {path: out/app.tar.gz, archive: false}}
";
        let ci = "on: pull_request
jobs:
  a: {uses: ./.github/workflows/build.yml, with: {target: web}}
  b: {uses: ./.github/workflows/build.yml, with: {target: '${{ matrix.to }}'}}
  c: {steps: [{uses: actions/download-artifact@v7}, {run: ./look}]}
  d: {steps: [{uses: actions/download-artifact@v7, with: {name: app-web-linux}}]}
";
        let w = knowing(&[("ci.yml", ci), ("build.yml", build)], "ci.yml");
        let names: Vec<_> = w.uploads().into_iter().map(|(name, _)| name).collect();
        assert_eq!(
            names,
            [
                "app-web-linux",
                "app.tar.gz",
                "app-<matrix.to>-linux",
                "app.tar.gz"
            ]
        );
        assert_eq!(w.fetches_all(), ["c"]);
    }
    #[test]
    fn a_name_stands_for_a_job_whatever_starts_it() {
        let ci = "on: [pull_request, push]
jobs:
  lint: {}
  test: {name: 'test (${{ matrix.os }})', if: github.event_name == 'push'}
  more: {uses: ./.github/workflows/more.yml}
";
        let more = "on: workflow_call\njobs: {unit: {}}\n";
        let w = knowing(&[("ci.yml", ci), ("more.yml", more)], "ci.yml");
        for (said, known) in [
            ("lint", true),
            ("test", true),
            ("test (linux)", true),
            ("ci.yml/lint", true),
            ("other.yml/lint", false),
            ("more / unit", true),
            ("more", true),
            ("li*", true),
            ("lnit", false),
        ] {
            assert_eq!(w.knows(said), known, "{said}");
        }
    }
    #[test]
    fn a_check_is_told_from_the_name_it_has_in_the_run_of_a_batch() {
        let all = [
            (
                "lit.yml",
                "jobs:\n  lit-ci: {uses: ./.github/workflows/ci.yml}\n  Tests of all:\n    strategy: {matrix: {os: [a, b]}}\n    uses: ./.github/workflows/more.yml\n  far: {uses: 'org/repo/.github/workflows/x.yml@v1'}\n  own: {steps: []}\n  land: {name: Land on main, needs: [lit-ci]}\n",
            ),
            (
                "ci.yml",
                "jobs:\n  test: {strategy: {matrix: {node: [18, 20]}}}\n  python: {uses: ./.github/workflows/python.yml}\n",
            ),
            ("python.yml", "jobs:\n  lint: {steps: []}\n"),
            ("more.yml", "jobs:\n  unit: {steps: []}\n"),
        ];
        let w = knowing(&all, "lit.yml");
        for (name, file, rest) in [
            ("lit-ci / test (18)", Some("ci.yml"), "test (18)"),
            ("lit-ci / python / lint", Some("ci.yml"), "python / lint"),
            // All of it was skipped.
            ("lit-ci", Some("ci.yml"), ""),
            ("Tests of all (a) / unit", Some("more.yml"), "unit"),
            ("far / test", None, "test"),
            ("own", Some("lit.yml"), "own"),
            ("Land on main", Some("lit.yml"), "Land on main"),
            ("nobody / knows", None, "knows"),
            ("nobody", None, "nobody"),
        ] {
            assert_eq!(w.place(name), (file, rest), "{name}");
        }
    }
    #[test]
    fn it_knows_which_jobs_can_have_a_name() {
        let all = [
            (
                "ci.yml",
                "jobs:\n  test:\n    strategy: {matrix: {node: [18, 20], include: [{node: 22, new: true}]}}\n    continue-on-error: ${{ matrix.new || false }}\n    if: github.event_name != 'push'\n  made:\n    strategy:\n      matrix: ${{ fromJSON(needs.plan.outputs.list) }}\n  any: {name: '${{ matrix.name }}', continue-on-error: true}\n  deploy: {if: github.event_name == 'push'}\n  after: {needs: [deploy]}\n  python: {uses: ./.github/workflows/python.yml, if: github.event_name == 'pull_request'}\n  far: {uses: 'org/repo/.github/workflows/x.yml@v1'}\n",
            ),
            (
                "python.yml",
                "jobs:\n  lint: {continue-on-error: \"${{ github.event_name != 'pull_request' }}\"}\n",
            ),
        ];
        let w = knowing(&all, "ci.yml");
        let said = |name: &str, event| {
            let found = w.named(name, event).into_iter();
            let found = found.map(|n| (n.id, n.open, n.runs, n.may_fail));
            found.collect::<Vec<_>>()
        };
        let one = |id: &str, open, runs, may_fail| vec![(id.to_owned(), open, runs, may_fail)];
        let (batch, pull) = (Event::Batch, Event::Pull("main"));
        let (yes, no) = (Some(true), Some(false));
        assert_eq!(said("test (18)", batch), one("test", false, yes, None));
        // One that calls nothing has nothing behind its name.
        assert_eq!(said("test / unit", batch), one("any", true, yes, yes));
        assert_eq!(said("made (x)", batch), one("made", true, yes, no));
        assert_eq!(said("linux-x64", batch), one("any", true, yes, yes));
        assert_eq!(said("deploy", batch), one("deploy", false, no, no));
        assert_eq!(said("after", batch), one("after", false, no, no));
        let lint = "python / lint";
        assert_eq!(said(lint, batch), one(lint, false, no, yes));
        assert_eq!(said(lint, pull), one(lint, false, yes, no));
        assert_eq!(said("python", batch), one("python", false, no, no));
        assert_eq!(said("far / whatever", batch), one("far", true, yes, no));
    }
    #[test]
    fn whoever_calls_a_workflow_settles_what_it_does() {
        let ci = "on: [push, pull_request]
jobs:
  quick: {uses: ./.github/workflows/run.yml, with: {what: quick}}
  full: {uses: ./.github/workflows/run.yml, with: {what: full}}
  live: {uses: ./.github/workflows/run.yml, with: {what: live, pull: \"${{ github.event_name == 'pull_request' }}\"}}
";
        let run = "on:
  workflow_dispatch: {inputs: {what: {default: full}}}
  workflow_call:
    inputs:
      what: {type: string}
      pull: {type: boolean, default: false}
jobs:
  unit: {if: inputs.what != 'live', steps: []}
  e2e: {if: inputs.what == 'full' && github.event_name == 'pull_request', steps: []}
  page: {if: inputs.pull, steps: []}
  after: {if: \"!inputs.pull && inputs.what == 'live'\", steps: []}
  inner: {uses: ./.github/workflows/inner.yml, with: {full: \"${{ inputs.what == 'full' }}\"}}
";
        let inner = "on: {workflow_call: {inputs: {full: {type: boolean}}}}
jobs:
  more: {if: inputs.full, steps: []}
  most: {if: inputs.what, steps: []}
";
        let files = [("ci.yml", ci), ("run.yml", run), ("inner.yml", inner)];
        let w = knowing(&files, "ci.yml");
        let only: Vec<_> = w.pulls_only("main").into_iter().map(|o| o.check).collect();
        assert_eq!(only, ["full / e2e", "live / page"]);
        let only = w.pushes_only("main");
        assert!(only.is_empty(), "{only:?}");
        assert!(w.follows_a_push("main"));
        let has = |name: &str| w.named(name, Event::Batch)[0].runs;
        for (name, runs) in [
            ("quick / unit", true),
            ("quick / e2e", false),
            ("live / unit", false),
            ("live / after", true),
            ("full / inner / more", true),
            ("quick / inner / more", false),
            ("full / inner / most", false),
        ] {
            assert_eq!(has(name), Some(runs), "{name}");
        }
        // By itself it is started without any, or with what GitHub fills in.
        let run = knowing(&files, "run.yml");
        assert_eq!(run.named("unit", Event::Pull("main"))[0].runs, Some(true));
        assert_eq!(run.named("unit", Event::Batch)[0].runs, None);
    }
    #[test]
    fn an_exception_stands_for_the_jobs_of_a_name() {
        for (said, name, stands) in [
            ("test", "test", true),
            ("test", "test (18)", true),
            ("test", "test / unit", true),
            ("test", "tests", false),
            ("test", "test/unit", false),
            ("test", "ci / test", false),
            ("ci.yml/test", "test (18)", true),
            ("cd.yml/test", "test", false),
            ("ci.yml/test", "ci.yml/test", true),
            ("ci/test", "test", false),
            ("ci/test", "ci/test", true),
            ("test on *", "test on linux", true),
            ("test on *", "test on linux / unit", true),
            ("test on *", "tests on linux", false),
            ("* / unit", "a / b / unit", true),
            ("* / unit", "a / unit / b", true),
            ("* / unit", "a / units", false),
            ("test (*) / unit", "test (a, b) / unit", true),
            ("ci.yml/*", "whatever", true),
            ("a*b*c", "a b b x c", true),
            ("a*b*c", "a c b", false),
        ] {
            assert_eq!(stands_for(said, "ci.yml", name), stands, "{said}: {name}");
        }
        assert!(!stands_for("ci.yml/test", "", "test") && stands_for("test", "", "test"));
        for (shown, said) in [
            ("test", "test"),
            ("on ${{ matrix.os }}", "on *"),
            ("${{ a }}-${{ b }} / x", "*-* / x"),
            ("${{ a }}${{ b }}, ${{ c }}", "*, *"),
            ("odd ${{ a", "odd *"),
        ] {
            assert_eq!(in_general(shown), said);
        }
    }
    #[test]
    fn it_tells_what_tests_a_batch_and_what_goes_with_a_name() {
        let ci = "on: pull_request
jobs:
  test: {if: github.event_name == 'pull_request', steps: [CODE]}
  title: {steps: [{uses: some/title@v1}]}
  build: {name: 'build (${{ matrix.os }})', steps: [CODE]}
  pages: {name: 'pages ${{ matrix.os }}', steps: [CODE]}
  all: {uses: ./.github/workflows/all.yml}
  each: {strategy: {matrix: {os: [a, b]}}, uses: ./.github/workflows/all.yml}
  any: {name: '${{ matrix.name }}', steps: [CODE]}
  unit: {steps: [CODE]}
";
        let all = "on: workflow_call
jobs:
  unit: {steps: [CODE]}
  title: {steps: [{uses: some/title@v1}]}
";
        let code = |text: &str| text.replace("CODE", "{uses: actions/checkout@v5}");
        let (ci, all) = (code(ci), code(all));
        let w = knowing(&[("ci.yml", &ci), ("all.yml", &all)], "ci.yml");
        let tests = w.tests();
        assert_eq!(
            tests,
            [
                "build (${{ matrix.os }})",
                "pages ${{ matrix.os }}",
                "all / unit",
                "each (${{ matrix }}) / unit",
                "${{ matrix.name }}",
                "unit"
            ]
        );
        for (said, goes) in [
            ("test", &[][..]),
            ("title", &[]),
            ("build", &[0]),
            ("ci.yml/build", &[0]),
            ("cd.yml/build", &[]),
            ("build (linux)", &[]),
            ("pages linux", &[]),
            ("pages *", &[1]),
            ("all", &[2]),
            ("all / unit", &[2]),
            ("all / title", &[]),
            ("al", &[]),
            ("each", &[3]),
            ("each / unit", &[]),
            ("each (*) / unit", &[3]),
            ("unit", &[5]),
            ("unit (3)", &[]),
            ("*", &[0, 1, 2, 3, 4, 5]),
        ] {
            let found = (0..tests.len()).filter(|i| w.goes_with(said, &tests[*i]));
            assert_eq!(found.collect::<Vec<_>>(), goes, "{said}");
        }
        assert!(w.has_check("all / title", "main") && w.has_check("test", "main"));
        assert!(w.has_check("pages *", "main") && w.has_check("unit (3)", "main"));
        assert!(!w.has_check("more", "main") && !w.has_check("cd.yml/unit", "main"));
    }
    #[test]
    fn a_job_that_a_batch_skips_can_take_others_along() {
        let ci = "on: pull_request
jobs:
  changes: {if: github.event_name == 'pull_request', steps: [CODE]}
  back: {needs: changes, if: needs.changes.outputs.back == 'true', steps: [CODE]}
  front: {needs: changes, if: always() && needs.changes.outputs.front == 'true', steps: [CODE]}
  docs: {needs: changes, if: \"always() && (github.event_name != 'pull_request' || needs.changes.outputs.docs)\", steps: [CODE]}
  note: {needs: back, steps: [{run: ./tell}]}
  all: {needs: [changes, back, front], if: always(), steps: [{run: ./look}]}
  gone: {needs: changes, if: always() && needs.changes.result == 'skipped', steps: [CODE]}
";
        let w = read(&ci.replace("CODE", "{uses: actions/checkout@v5}"));
        let only = w.pulls_only("main");
        let names: Vec<_> = only.iter().map(|o| o.check.as_str()).collect();
        assert_eq!(names, ["changes", "back", "front", "note"]);
        let held = |name: &str, code| (name.to_owned(), code);
        assert_eq!(
            only[0].holds,
            [held("back", true), held("front", true), held("note", false)]
        );
        assert_eq!(only[1].holds, [held("note", false)]);
        assert!(only[2].holds.is_empty() && only[3].holds.is_empty());
        assert_eq!(w.tests(), ["docs", "all", "gone"]);
    }
    #[test]
    fn what_an_action_of_the_repository_does_counts_for_its_job() {
        let ci = "on: pull_request
jobs:
  test: {steps: [{uses: $/tools/get}, {run: ./test}]}
  title: {steps: [{uses: $/tools/look}]}
  open: {steps: [{run: ./tell}, {uses: $/tools/gone}]}
  changes: {steps: [{uses: $/tools/changes}]}
  known: {steps: [{uses: $/tools/get}, {uses: $/tools/changes}]}
";
        let action = |steps: &str| format!("runs: {{using: composite, steps: [{steps}]}}\n");
        let at = |path: &str| {
            let steps = match local(path)? {
                "tools/get" => "{uses: actions/checkout@v5}, {uses: $/tools/keep}",
                "tools/keep" => "{uses: actions/upload-artifact@v6, with: {name: dist}}, {uses: actions/upload-artifact@v6, with: {name: more}, if: inputs.more}, {uses: actions/upload-artifact@v6, with: {name: '${{ inputs.name }}'}}",
                "tools/look" => "{run: gh pr view}",
                "tools/changes" => "{uses: dorny/paths-filter@v3}",
                _ => return None,
            };
            Some(Workflow::read(&path[2..], action(steps)))
        };
        let mut w = read(ci);
        w.follow(&at, &[]);
        assert_eq!(w.tests(), ["test", "open", "changes", "known"]);
        assert_eq!(w.pulls_too(), [("title".to_owned(), false)]);
        assert_eq!(w.unsaid(), ["open", "changes"]);
        let blind = ("changes".to_owned(), "tools/changes", true);
        assert_eq!(w.blind(), [blind]);
        let of = |name: &str, sure| (name.to_owned(), sure);
        let once = [
            of("dist", true),
            of("more", false),
            of("<inputs.name>", true),
        ];
        assert_eq!(w.uploads(), [once.clone(), once].concat());
        assert_eq!(w.files().len(), 5);
    }
    #[test]
    fn a_job_passes_without_some_of_what_it_calls() {
        let ci = "on: pull_request
jobs:
  docs: {uses: $/.github/workflows/docs.yml}
  all: {needs: [docs], if: always(), steps: []}
";
        let docs = "on: workflow_call
jobs:
  ids: {if: github.event_name == 'pull_request', steps: []}
  told: {needs: [ids], if: always(), steps: []}
";
        for (docs, notices) in [
            (docs.to_owned(), false),
            (docs.replace("if: always()", "if: success()"), true),
        ] {
            let w = knowing(&[("ci.yml", ci), ("docs.yml", &docs)], "ci.yml");
            let waiting = w.waiting("docs / ids").into_iter();
            let waiting: Vec<_> = waiting.map(|w| (w.check, w.file, w.notices)).collect();
            let of = |check: &str, file: &str, notices| (check.into(), file.into(), notices);
            let told = of("docs / told", "docs.yml", true);
            assert_eq!(waiting, [told, of("all", "ci.yml", notices)]);
        }
    }
    #[test]
    fn it_looks_into_what_a_workflow_uses() {
        let all = "on: workflow_call
jobs:
  unit: {steps: [CODE, {uses: ./tools/test}]}
  e2e: {if: github.event_name == 'pull_request', steps: [CODE]}
  more: {uses: ./.github/workflows/more.yml}
  far: {uses: some/where/.github/workflows/x.yml@v1}
";
        let more = "on: workflow_call
concurrency: more
jobs:
  title: {name: Title, steps: [{uses: some/title@v1}], if: github.head_ref}
  again: {uses: ./.github/workflows/all.yml}
";
        let action = "runs:
  using: composite
  steps:
    - run: ./test
    - if: github.ref == 'refs/heads/main'
      run: ./publish
";
        let at = |path: &str| {
            let (file, text) = match path {
                "./.github/workflows/all.yml" => ("all.yml", all),
                "./.github/workflows/more.yml" => ("more.yml", more),
                "./tools/test" => ("tools/test/action.yml", action),
                _ => return None,
            };
            let text = text.replace("CODE", "{uses: actions/checkout@v5}");
            Some(Workflow::read(file, text))
        };
        let mut ci = read(
            "on: [push, pull_request]
jobs:
  all: {uses: ./.github/workflows/all.yml}
  gone: {uses: ./.github/workflows/gone.yml}
",
        );
        assert!(!ci.follows_a_push("main") && ci.pulls_only("main").is_empty());
        ci.follow(&at, &[]);
        let files = |all: Vec<&Workflow>| all.iter().map(|w| w.file.clone()).collect::<Vec<_>>();
        assert_eq!(
            files(ci.files()),
            ["ci.yml", "all.yml", "more.yml", "tools/test/action.yml"]
        );
        assert_eq!(
            files(ci.calls(Event::Batch)),
            ["ci.yml", "all.yml", "more.yml"]
        );
        let unread: Vec<_> = ci
            .calls(Event::Batch)
            .iter()
            .flat_map(|w| w.unread())
            .collect();
        assert_eq!(
            unread,
            [
                "./.github/workflows/gone.yml",
                "some/where/.github/workflows/x.yml@v1",
                "./.github/workflows/all.yml"
            ]
        );
        let only = |check: &str, file: &str, about| Only {
            check: check.to_owned(),
            file: file.to_owned(),
            about,
            tests: false,
            lands: false,
            holds: vec![],
        };
        assert_eq!(
            ci.pulls_only("main"),
            [
                only("all / e2e", "all.yml", About::Code),
                only("all / more / Title", "more.yml", About::Pull)
            ]
        );
        assert_eq!(ci.reports("all / unit (3)"), Some(About::Code));
        assert_eq!(ci.reports("all / more / Title"), Some(About::Pull));
        assert_eq!(ci.reports("all / far / anything"), Some(About::Code));
        assert_eq!((ci.reports("all"), ci.reports("all / no")), (None, None));
        // It calls itself once more, and what is elsewhere may well be a test.
        let tests = ["all / unit", "all / more / again", "all / far"];
        assert_eq!(ci.tests(), [tests[0], tests[1], tests[2], "gone"]);
        // The step in the action.
        assert!(ci.follows_a_push("main") && !ci.follows_a_push("next"));
        // It still knows them when its text has changed.
        assert!(ci.add_trigger("workflow_call") && ci.files().len() == 4);
    }
    #[test]
    fn the_caller_grants_what_the_jobs_ask_for() {
        let with = |text: &str, writes: bool| {
            let found = read(&format!("on: push\n{text}")).permissions(writes);
            let all = found.map(|all| {
                let all = all.iter().map(|(s, l)| format!("{s} {l}"));
                all.collect::<Vec<_>>().join(", ")
            });
            all.unwrap_or("default".into())
        };
        let grants = |text: &str| with(text, false);
        assert_eq!(grants("jobs: {a: {}, b: {}}"), "default");
        assert_eq!(grants("permissions: {}\njobs: {a: {}}"), "contents read");
        assert_eq!(
            grants("jobs: {a: {permissions: {checks: write, issues: none}}, b: {}}"),
            "checks write, contents read, packages read"
        );
        // Where a job that names none may write, it can do so in a batch too.
        let some = "jobs: {a: {permissions: {models: read}}, b: {}}";
        let rights = with(some, true);
        assert!(rights.contains("checks write") && rights.contains("models read"));
        assert!(!rights.contains("id-token"), "{rights}");
        assert_eq!(read(some).silent_jobs(), ["b"]);
        assert_eq!(with("jobs: {a: {}, b: {}}", true), "default");
        let mixed = "jobs: {a: {permissions: read-all}, b: {permissions: {checks: write}}}";
        assert_eq!(grants(mixed), "write-all ");
        assert_eq!(
            grants("permissions: read-all\njobs: {a: {permissions: {checks: write}}}"),
            "write-all "
        );
        assert_eq!(grants("permissions: read-all\njobs: {a: {}}"), "read-all ");
    }
    #[test]
    fn brackets_and_anchors_read_as_what_they_stand_for() {
        let doc = Yaml::read(
            r#"
a: &rights
  contents: read
b: *rights
c: [cron: "0 1 * * *", {d: [1, "2, 3"], e: }, 'f: g']
h:
  [
    x,
    "y",
  ]
i: {
  j: k:l, "m": n
}
o: &p one
  line
q: [*p]
"#,
        );
        let text = |s: &str| Yaml::Text(s.to_owned());
        let map = |entries: &[(&str, Yaml)]| {
            let entries = entries.iter().map(|(k, v)| (k.to_string(), v.clone()));
            Yaml::Map(entries.collect())
        };
        let rights = map(&[("contents", text("read"))]);
        assert_eq!(doc.get("a"), Some(&rights));
        assert_eq!(doc.get("b"), Some(&rights));
        let numbers = Yaml::List(vec![text("1"), text("2, 3")]);
        let c = Yaml::List(vec![
            map(&[("cron", text("0 1 * * *"))]),
            map(&[("d", numbers), ("e", Yaml::Nothing)]),
            text("f: g"),
        ]);
        assert_eq!(doc.get("c"), Some(&c));
        assert_eq!(doc.get("h"), Some(&Yaml::List(vec![text("x"), text("y")])));
        let i = map(&[("j", text("k:l")), ("m", text("n"))]);
        assert_eq!(doc.get("i"), Some(&i));
        assert_eq!(doc.get("o"), Some(&text("one line")));
        assert_eq!(doc.entries().len(), 7);
    }
    #[test]
    fn filters_say_which_branches_start_a_workflow() {
        let runs = |on: &str, branch: &str| {
            let w = read(on);
            (
                w.runs_for("push", branch),
                w.runs_for("pull_request", branch),
            )
        };
        assert_eq!(runs(CI, "main"), (true, true));
        assert_eq!(runs(CI, "release/1/x"), (true, true));
        assert_eq!(runs(CI, "topic"), (false, true));
        assert_eq!(runs("on: [push, pull_request]", "x"), (true, true));
        assert_eq!(runs("on: {push: {tags: ['v*']}}", "main"), (false, false));
        let on =
            "on:\n  push:\n    branches: ['*', '!wip']\n  pull_request:\n    types: [closed]\n";
        assert_eq!(runs(on, "main"), (true, false));
        assert_eq!(runs(on, "a/b"), (false, false));
        assert_eq!(runs(on, "wip"), (false, false));
        let on = "on:\n  push:\n    branches-ignore: [main]\n";
        assert_eq!(runs(on, "main"), (false, false));
        assert_eq!(runs(on, "topic"), (true, false));
        for (pattern, name, fits) in [
            ("feature/*", "feature/a", true),
            ("feature/*", "feature/a/b", false),
            ("**", "a/b", true),
            ("**/x", "a/b/x", true),
            ("v*.x", "v1.x", true),
            ("v*.x", "v1.y", false),
            // GitHub's own examples.
            ("v[12].[0-9]+.[0-9]+", "v1.10.1", true),
            ("v[12].[0-9]+.[0-9]+", "v3.0.0", false),
            ("v[12].[0-9]+.[0-9]+", "main", false),
            ("*feature", "ver-10-feature", true),
            ("[CB]at", "Bat", true),
            ("[CB]at", "Rat", false),
            ("[1-2]00", "200", true),
            ("releases?", "release", true),
            ("releases?", "releasess", false),
            (r"a\+b\*", "a+b*", true),
            (r"a\+b\*", "aab*", false),
            ("release/[0-9]+.x", "main", false),
        ] {
            assert_eq!(matches(pattern, name), fits, "{pattern} {name}");
        }
        for name in ["CI", "Build C++", "[ci] what?", r"a\b", "!x *"] {
            assert!(matches(&literally(name), name), "{name}");
            assert!(!matches(&literally(name), "CIx"), "{name}");
        }
        let on = "on:\n  pull_request_target:\n    types: [labeled]\n    branches: [main]\n";
        assert!(!read(on).runs_for("pull_request_target", "main"));
        let on = "on:\n  pull_request_target:\n    types: [opened, edited]\n";
        assert!(read(on).runs_for("pull_request_target", "main"));
    }
    #[test]
    fn a_concurrency_group_gets_a_name_of_its_own() {
        let mut ci = read(CI);
        assert!(ci.name_groups("ci"));
        let named = "\n  group: ci-${{ github.workflow }}-${{ github.ref }}\n";
        assert!(ci.text.contains(named));
        let mut flow = read("on: push\nconcurrency: {group: \"${{github.workflow}}-x\", cancel-in-progress: true}\nname: ${{ github.workflow }}\n");
        assert!(flow.name_groups("a"));
        assert!(
            flow.text
                .contains("{group: \"a-${{ github.workflow }}-x\", cancel")
                && flow.text.contains("name: ${{ github.workflow }}\n")
        );
        // What only a pull request has gives way to the branch.
        let parts = |group: &str| {
            let mut flow = read(&format!("on: push\nconcurrency:\n  group: {group}\n"));
            flow.part_groups().then(|| flow.groups()[0].said.to_owned())
        };
        for (group, now) in [
            (
                "ci-${{ github.head_ref }}",
                Some("ci-${{ github.head_ref || github.ref }}"),
            ),
            (
                "'a ${{github.workflow}} ${{github.event.number}}' # x",
                Some("a ${{github.workflow}} ${{ github.event.number || github.ref }}"),
            ),
            ("ci-${{ github.head_ref }}-${{ github.sha }}", None),
            ("lab-${{ inputs.ring }}", None),
            ("lab", None),
        ] {
            assert_eq!(parts(group).as_deref(), now, "{group}");
        }
        let mut flow = read("on: push\nconcurrency: {group: \"${{ github.head_ref }}\"}\njobs:\n  b:\n    concurrency: ${{ github.head_ref }}\n");
        assert!(flow.part_groups() && !flow.part_groups());
        let both = "${{ github.head_ref || github.ref }}";
        assert_eq!(flow.text.matches(both).count(), 2);
        let mut flow = read("on: push\r\nconcurrency:\r\n  group: ${{ github.workflow }}-${{ github.head_ref }}\r\n  cancel-in-progress: true\r\n");
        assert!(flow.name_groups("ci") && flow.part_groups());
        assert_eq!(
            flow.text,
            format!(
                "on: push\r\nconcurrency:\r\n  group: ci-${{{{ github.workflow }}}}-{both}\r\n  cancel-in-progress: true\r\n"
            )
        );

        // One that never runs for a batch has no part in it.
        let jobs = "on: push
jobs:
  a: {concurrency: a}
  b: {concurrency: {group: b, cancel-in-progress: \"${{ github.event_name == 'push' }}\"}, needs: a}
  c: {concurrency: {group: c, cancel-in-progress: true, queue: max}, if: github.repository == 'o/r'}
  d: {concurrency: d, if: github.ref == 'refs/heads/main'}
  e: {concurrency: e, needs: [b, d]}
";
        let jobs = read(jobs);
        let groups = jobs.groups().into_iter();
        let told: Vec<_> = groups
            .map(|g| (g.said, g.cancels, g.queues, g.runs))
            .collect();
        assert_eq!(
            told,
            [
                ("a", Some(false), false, Some(true)),
                ("b", Some(false), false, Some(true)),
                ("c", Some(true), true, None)
            ]
        );
    }
    #[test]
    fn what_only_follows_a_push_is_told_from_the_rest() {
        let follows = |job: &str| {
            let ci = read(&format!("on: push\njobs:\n  a: {job}\n"));
            ci.follows_a_push("main")
        };
        assert!(!follows("{runs-on: x, steps: [{run: make}]}"));
        assert!(!follows("{if: github.event_name == 'pull_request'}"));
        assert!(follows("{environment: production}"));
        assert!(follows("{if: \"github.ref == 'refs/heads/main'\"}"));
        assert!(!follows("{if: \"github.ref == 'refs/heads/next'\"}"));
        assert!(!follows(
            "{environment: preview, if: \"github.event_name == 'pull_request'\"}"
        ));
        assert!(follows(
            "{steps: [{if: \"github.event_name == 'push'\", run: ./publish}]}"
        ));
        assert!(follows(
            "{steps: [{if: \"${{ github.event_name != 'pull_request' }}\", run: ./publish}]}"
        ));
        assert!(follows(
            "{steps: [{uses: build, with: {push: \"${{ github.event_name != 'pull_request' }}\"}}]}"
        ));
        assert!(!follows(
            "{steps: [{uses: build, with: {tag: \"${{ github.event_name == 'push' && 'a' || 'b' }}\"}}]}"
        ));
        assert!(!follows(
            "{concurrency: {group: a, cancel-in-progress: \"${{ github.event_name == 'push' }}\"}}"
        ));
        // A pull request can ask for the first one, and the second one does more for a push.
        let asked = "contains(github.event.pull_request.labels.*.name, 'slow')";
        assert!(follows(&format!(
            "{{if: \"github.event_name == 'push' || {asked}\"}}"
        )));
        // A script can ask as well.
        for (script, more) in [
            (
                "if [ \"$GITHUB_REF\" = refs/heads/main ]; then ./publish; fi",
                true,
            ),
            ("case $GITHUB_EVENT_NAME in push) ./publish ;; esac", true),
            ("[[ ${{ github.event_name }} == push ]] && ./publish", true),
            ("./test --name \"$GITHUB_REF\"", false),
            ("if [ -n \"$CI\" ]; then make; fi", false),
        ] {
            assert_eq!(
                follows(&format!("{{steps: [{{run: '{script}'}}]}}")),
                more,
                "{script}"
            );
        }
        let all = "'[1, 2, 3]' || '[1]'";
        assert!(follows(&format!("{{strategy: {{matrix: {{n: \"${{{{ fromJSON(github.event_name == 'push' && {all}) }}}}\"}}}}}}")));
        assert!(!follows(
            "{strategy: {matrix: {n: \"${{ fromJSON('[1, 2]') }}\"}}}"
        ));
    }
    #[test]
    fn a_trigger_is_added_in_the_style_of_the_file() {
        let add = |on: &str| with_trigger(&format!("name: x\n{on}jobs: {{}}\n"), "workflow_call");
        let made = |on: &str| Some(format!("name: x\n{on}jobs: {{}}\n"));
        assert_eq!(add("on: push\n"), made("on: [push, workflow_call]\n"));
        assert_eq!(
            add("on: [push, pull_request] # both\n"),
            made("on: [push, pull_request, workflow_call] # both\n")
        );
        assert_eq!(
            add("on: {push: {branches: [main]}}\n"),
            made("on: {push: {branches: [main]}, workflow_call: {}}\n")
        );
        assert_eq!(
            add("on:\n  # first\n  push:\n    branches: [main]\n"),
            made("on:\n  # first\n  workflow_call:\n  push:\n    branches: [main]\n")
        );
        assert_eq!(add("on:\n- push\n"), made("on:\n- workflow_call\n- push\n"));
        assert_eq!(
            with_trigger("\"on\":\r\n    push:\r\n", "workflow_dispatch").unwrap(),
            "\"on\":\r\n    workflow_dispatch:\r\n    push:\r\n"
        );
        // Where it is not sure, lit leaves the file alone.
        assert_eq!(
            add("on:\n  pull_request # all\n"),
            made("on:\n  [pull_request, workflow_call] # all\n")
        );
        for odd in [
            "on:\n",
            "",
            "on: [push,\n  pull_request]\n",
            "on: *events\n",
        ] {
            assert_eq!(add(odd), None, "{odd}");
        }
        let mut ci = read(CI);
        assert!(ci.add_trigger("workflow_call") && ci.has("workflow_call"));
        assert!(ci
            .text
            .contains("  # every one\n  workflow_call:\n  push:\n"));
    }
}
