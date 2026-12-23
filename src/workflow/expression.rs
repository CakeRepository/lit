//! What the expressions of a workflow come to, as far as that can be told before anything has run:
//! whether a job runs for a batch, and with whom it shares a concurrency group there.
use crate::json::{self, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Stands for what every batch has another of: its branch, its commit and its run.
const OWN: &str = "<of this batch>";

/// The names of those.
const OWNED: [&str; 7] = [
    "github.ref",
    "github.ref_name",
    "github.sha",
    "github.run_id",
    "github.run_number",
    "github.workflow_ref",
    "github.workflow_sha",
];

/// What a pull request or a push says of itself, so that a condition can single some out.
const SAYS: [&str; 9] = [
    "github.event.head_commit.",
    "github.event.label.",
    "github.event.pull_request.body",
    "github.event.pull_request.head.ref",
    "github.event.pull_request.labels",
    "github.event.pull_request.title",
    "github.event.pull_request.user.login",
    "github.event.sender.login",
    "github.head_ref",
];

/// Stands for that where it is nothing any condition asks for.
const PLAIN: &str = "\u{1}";

/// What starts a workflow.
#[derive(Clone, Copy)]
pub enum Event<'a> {
    /// A pull request into this branch.
    Pull(&'a str),
    /// A push to this branch.
    Push(&'a str),
    /// GitHub's merge queue, for some pull requests into this branch.
    Queue(&'a str),
    /// lit, after a landing on this branch.
    Landing(&'a str),
    /// lit, to test a batch. Its own workflow, called `lit`, calls the one that the expression is in.
    Batch,
    /// Something else, of which nothing is known.
    Other,
    /// One of these, the way it is seen by a workflow that a job calls. That fills in the inputs, or
    /// nothing is known of them.
    Called(&'a Event<'a>, Option<&'a Inputs>),
    /// One of these, where it skipped the jobs of these names.
    Skipped(&'a Event<'a>, &'a BTreeSet<&'a str>),
    /// One of these like any other: no condition singles it out by a label or a name.
    Plain(&'a Event<'a>),
}
impl Event<'_> {
    /// What `github.event` holds.
    fn tells(self, key: &str) -> bool {
        let keys: &[&str] = match self {
            Self::Pull(_) => &["action", "changes", "label", "number", "pull_request"],
            Self::Push(_) => &[
                "after",
                "before",
                "commits",
                "compare",
                "created",
                "deleted",
                "forced",
                "head_commit",
                "pusher",
                "ref",
            ],
            Self::Queue(_) => &["action", "merge_group"],
            // GitHub fills in what the workflow's own inputs are by default.
            Self::Landing(_) => &["inputs", "ref", "workflow"],
            Self::Batch => &["ref", "workflow"],
            Self::Other => return true,
            Self::Called(event, _) | Self::Skipped(event, _) | Self::Plain(event) => {
                return event.tells(key)
            }
        };
        let all = ["enterprise", "organization", "repository", "sender"];
        keys.contains(&key) || all.contains(&key)
    }
    fn says(self, name: &str) -> Said {
        let text = |s: &str| Said::Text(s.to_owned());
        let some = || Said::Some(name.to_owned());
        let open = || Said::Open(name.to_owned());
        match (name, self) {
            ("true" | "false", _) => Said::Bool(name == "true"),
            ("null", _) => Said::Null,
            (_, Self::Called(event, inputs)) => match (name.strip_prefix("inputs."), inputs) {
                (None, _) => event.says(name),
                (_, None) => open(),
                (Some(input), Some(inputs)) => inputs.says(input),
            },
            (_, Self::Skipped(event, jobs)) => {
                let of = name.strip_prefix("needs.").and_then(|n| n.split_once('.'));
                match of.filter(|(job, _)| jobs.contains(job)) {
                    Some((_, "result")) => text("skipped"),
                    Some(_) => Said::Null,
                    None => event.says(name),
                }
            }
            ("github.actor" | "github.triggering_actor", Self::Plain(_)) => text(PLAIN),
            (_, Self::Plain(event)) => match event.says(name) {
                Said::Some(_) | Said::Open(_) if SAYS.iter().any(|s| name.starts_with(s)) => {
                    text(PLAIN)
                }
                said => said,
            },
            (_, Self::Other) => open(),
            ("github.event_name", Self::Pull(_)) => text("pull_request"),
            ("github.event_name", Self::Push(_)) => text("push"),
            ("github.event_name", Self::Queue(_)) => text("merge_group"),
            ("github.event_name", _) => text("workflow_dispatch"),
            ("github.workflow", Self::Batch) => text("lit"),
            ("github.ref_type", _) => text("branch"),
            ("github.ref", Self::Push(branch) | Self::Landing(branch)) => {
                Said::Text(format!("refs/heads/{branch}"))
            }
            ("github.ref_name", Self::Push(branch) | Self::Landing(branch)) => text(branch),
            ("github.ref", Self::Queue(branch)) => {
                Said::Text(format!("refs/heads/gh-readonly-queue/{branch}/<group>"))
            }
            ("github.ref_name", Self::Queue(branch)) => {
                Said::Text(format!("gh-readonly-queue/{branch}/<group>"))
            }
            ("github.ref", Self::Batch) => Said::Text(format!("refs/heads/lit/flight/{OWN}")),
            ("github.ref_name", Self::Batch) => Said::Text(format!("lit/flight/{OWN}")),
            ("github.ref", Self::Pull(_)) => text("refs/pull/<number>/merge"),
            ("github.ref_name", Self::Pull(_)) => text("<number>/merge"),
            ("github.base_ref" | "github.event.pull_request.base.ref", Self::Pull(branch)) => {
                text(branch)
            }
            ("github.head_ref" | "github.event.pull_request", Self::Pull(_)) => some(),
            // lit lands no draft, and nothing from a fork.
            (
                "github.event.pull_request.draft" | "github.event.pull_request.head.repo.fork",
                Self::Pull(_),
            ) => Said::Bool(false),
            (
                "github.event.pull_request.head.repo.full_name"
                | "github.event.pull_request.base.repo.full_name",
                Self::Pull(_),
            ) => Said::Some("github.repository".to_owned()),
            (
                "github.event.pull_request.head.repo.owner.login"
                | "github.event.pull_request.base.repo.owner.login",
                Self::Pull(_),
            ) => Said::Some("github.repository_owner".to_owned()),
            ("github.head_ref" | "github.base_ref", _) => text(""),
            ("github.actor" | "github.triggering_actor", Self::Landing(_) | Self::Batch) => {
                text("github-actions[bot]")
            }
            // Each batch is the first try of a run of its own.
            ("github.run_attempt", _) => Said::Number(1.0),
            _ => match name.split_once('.') {
                Some(("github", rest)) => match rest.strip_prefix("event.") {
                    Some(rest) if self.tells(rest.split('.').next().unwrap_or(rest)) => open(),
                    Some(_) => Said::Null,
                    None if rest == "event" || rest.contains('*') => open(),
                    // Nothing else in there has parts.
                    None if rest.contains('.') => Said::Null,
                    None => some(),
                },
                // It has some where someone starts it, and where another workflow calls it.
                Some(("inputs", _)) if !matches!(self, Self::Landing(_) | Self::Batch) => {
                    Said::Null
                }
                _ => match name.parse() {
                    Ok(number) if !name.starts_with(char::is_alphabetic) => Said::Number(number),
                    _ => open(),
                },
            },
        }
    }
}

/// What a job fills in for the inputs of the workflow that it calls.
#[derive(Clone, Default)]
pub struct Inputs(BTreeMap<String, Said>);
impl Inputs {
    /// One more, with its type there, and what it is given where `event` started the job: None if
    /// that is nothing.
    pub fn add(&mut self, name: &str, kind: &str, value: Option<&str>, event: Event) {
        let value = value.unwrap_or("");
        let said = match alone(value) {
            Some(inner) => Reader::read(inner, event),
            None if value.contains("${{") => Said::Some(value.to_owned()),
            None => Said::Text(value.to_owned()),
        };
        // Whatever it was, there it is of that type.
        let said = match (kind, said.known().as_deref()) {
            (_, None) => said,
            ("boolean", Some("true")) => Said::Bool(true),
            ("boolean", Some("" | "false")) => Said::Bool(false),
            ("number", Some("")) => Said::Number(0.0),
            ("number", Some(text)) => match text.parse() {
                Ok(number) => Said::Number(number),
                Err(_) => Said::Open(value.to_owned()),
            },
            ("boolean", Some(_)) => Said::Open(value.to_owned()),
            (_, Some(text)) => Said::Text(text.to_owned()),
        };
        self.0.insert(name.to_ascii_lowercase(), said);
    }
    /// One more, that somebody still has to fill in.
    pub fn ask(&mut self, name: &str) {
        let open = Said::Open(format!("inputs.{name}"));
        self.0.insert(name.to_ascii_lowercase(), open);
    }
    fn says(&self, name: &str) -> Said {
        let said = self.0.get(&name.to_ascii_lowercase());
        said.cloned().unwrap_or(Said::Null)
    }
}

/// What an expression comes to.
#[derive(Clone, Debug, PartialEq)]
enum Said {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Said>),
    /// Something that only shows later, but is there.
    Some(String),
    /// Anything.
    Open(String),
}
impl Said {
    fn holds(&self) -> Option<bool> {
        match self {
            Self::Null => Some(false),
            Self::Bool(yes) => Some(*yes),
            Self::Number(number) => Some(*number != 0.0),
            Self::Text(text) => Some(!text.is_empty()),
            Self::List(_) | Self::Some(_) => Some(true),
            Self::Open(_) => None,
        }
    }
    /// The text it is, if that is known.
    fn known(&self) -> Option<String> {
        match self {
            Self::Null => Some(String::new()),
            Self::Bool(yes) => Some(yes.to_string()),
            Self::Number(number) => Some(number.to_string()),
            Self::Text(text) => Some(text.clone()),
            Self::List(_) | Self::Some(_) | Self::Open(_) => None,
        }
    }
    /// How it counts where it is compared with something of another kind.
    fn number(&self) -> Option<f64> {
        match self {
            Self::Null => Some(0.0),
            Self::Bool(yes) => Some(f64::from(u8::from(*yes))),
            Self::Number(number) => Some(*number),
            Self::Text(text) if text.trim().is_empty() => Some(0.0),
            Self::Text(text) => text.trim().parse().ok(),
            Self::List(_) | Self::Some(_) | Self::Open(_) => None,
        }
    }
    fn is(&self, other: &Self) -> Option<bool> {
        match (self, other) {
            _ if self == other => Some(true),
            (Self::Text(a), Self::Text(b)) => Some(a.eq_ignore_ascii_case(b)),
            (Self::Open(_), _) | (_, Self::Open(_)) | (Self::Some(_), Self::Some(_)) => None,
            (Self::Some(_), Self::Text(t)) | (Self::Text(t), Self::Some(_)) if !t.is_empty() => {
                None
            }
            (a, b) => Some(a.number().is_some() && a.number() == b.number()),
        }
    }
    /// What stands in a name that it is part of.
    fn shown(&self) -> String {
        match self {
            Self::Some(words) | Self::Open(words) => {
                let apart = |c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.';
                let own = words.split(apart).any(|name| OWNED.contains(&name));
                let words: Vec<_> = words.split_whitespace().collect();
                format!("<{}>{}", words.join(" "), if own { OWN } else { "" })
            }
            known => known.known().unwrap_or_default(),
        }
    }
}

/// Reads an expression, and works out what it comes to for `event`.
struct Reader<'a> {
    rest: &'a str,
    event: Event<'a>,
}
impl<'a> Reader<'a> {
    fn read(expression: &'a str, event: Event<'a>) -> Said {
        let mut reader = Self {
            rest: expression,
            event,
        };
        match reader.any() {
            Some(said) if reader.rest.trim().is_empty() => said,
            _ => Said::Open(expression.to_owned()),
        }
    }
    fn eat(&mut self, sign: &str) -> bool {
        self.rest = self.rest.trim_start();
        let rest = self.rest.strip_prefix(sign);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }
    /// What was read since `start`.
    fn since(&self, start: &str) -> String {
        start[..start.len() - self.rest.len()].trim().to_owned()
    }
    fn any(&mut self) -> Option<Said> {
        let start = self.rest;
        let mut left = self.all()?;
        while self.eat("||") {
            let right = self.all()?;
            left = match (left.holds(), right.holds()) {
                (Some(true), _) => left,
                (Some(false), _) => right,
                (None, Some(true)) => Said::Some(self.since(start)),
                (None, _) => Said::Open(self.since(start)),
            };
        }
        Some(left)
    }
    fn all(&mut self) -> Option<Said> {
        let start = self.rest;
        let mut left = self.equal()?;
        while self.eat("&&") {
            let right = self.equal()?;
            left = match (left.holds(), right.holds()) {
                (Some(false), _) => left,
                (Some(true), _) => right,
                (None, Some(false)) => Said::Bool(false),
                (None, _) => Said::Open(self.since(start)),
            };
        }
        Some(left)
    }
    fn equal(&mut self) -> Option<Said> {
        let start = self.rest;
        let mut left = self.one()?;
        loop {
            let same = self.eat("==");
            let less = !same && self.eat("<");
            let more = !same && !less && self.eat(">");
            if !same && !less && !more && !self.eat("!=") {
                return Some(left);
            }
            let even = (less || more) && self.eat("=");
            let right = self.one()?;
            let yes = match (left.number(), right.number()) {
                _ if !less && !more => left.is(&right).map(|is| is == same),
                (Some(a), Some(b)) if a == b => Some(even),
                (Some(a), Some(b)) => Some((a < b) == less),
                _ => None,
            };
            left = yes.map_or_else(|| Said::Open(self.since(start)), Said::Bool);
        }
    }
    fn one(&mut self) -> Option<Said> {
        let start = self.rest;
        if self.eat("!") {
            let not = self.one()?.holds();
            return Some(not.map_or_else(|| Said::Open(self.since(start)), |yes| Said::Bool(!yes)));
        }
        if self.eat("(") {
            let inner = self.any()?;
            return self.eat(")").then_some(inner);
        }
        if self.eat("'") {
            let mut text = String::new();
            loop {
                let (part, rest) = self.rest.split_once('\'')?;
                text += part;
                self.rest = rest;
                // Two of them stand for one.
                let Some(rest) = rest.strip_prefix('\'') else {
                    return Some(Said::Text(text));
                };
                text.push('\'');
                self.rest = rest;
            }
        }
        let fine = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*');
        let end = self.rest.find(|c| !fine(c)).unwrap_or(self.rest.len());
        let (name, rest) = self.rest.split_at(end);
        self.rest = rest;
        if name.is_empty() {
            return None;
        }
        if self.eat("(") {
            let mut given = Vec::new();
            while !self.eat(")") {
                given.push(self.any()?);
                if !self.eat(",") && !self.rest.starts_with(')') {
                    return None;
                }
            }
            return Some(called(name, &given).unwrap_or_else(|| Said::Open(self.since(start))));
        }
        let mut whole = true;
        while self.eat("[") {
            whole = false;
            self.any()?;
            if !self.eat("]") {
                return None;
            }
            self.rest = self.rest.trim_start_matches(fine);
        }
        Some(match whole {
            true => self.event.says(name),
            false => Said::Open(self.since(start)),
        })
    }
}
/// What `fromJSON` makes of `value`.
fn from_json(value: &Value) -> Option<Said> {
    Some(match value {
        Value::Null => Said::Null,
        Value::Bool(yes) => Said::Bool(*yes),
        Value::Number(number) => Said::Number(number.parse().ok()?),
        Value::String(text) => Said::Text(text.clone()),
        Value::Array(all) => Said::List(all.iter().map(from_json).collect::<Option<_>>()?),
        Value::Object(_) => Said::Some(json::canonical(value)),
        Value::PathBytes(_) => return None,
    })
}
/// What a function comes to, where all goes well.
fn called(name: &str, given: &[Said]) -> Option<Said> {
    let name = name.to_ascii_lowercase();
    match (name.as_str(), given) {
        ("fromjson", [text]) => return from_json(&json::parse(&text.known()?).ok()?),
        ("contains", [Said::List(all), one]) => {
            let is: Vec<_> = all.iter().map(|part| part.is(one)).collect();
            let known = is.contains(&Some(true)) || is.iter().all(Option::is_some);
            return known.then(|| Said::Bool(is.contains(&Some(true))));
        }
        _ => {}
    }
    let texts: Option<Vec<_>> = given.iter().map(Said::known).collect();
    let texts: Vec<_> = texts?.iter().map(|t| t.to_ascii_lowercase()).collect();
    let yes = match (name.as_str(), texts.as_slice()) {
        ("always" | "success", []) => true,
        ("failure" | "cancelled", []) => false,
        // Between `<` and `>` stands what lit does not know of a text.
        ("startswith", [all, part]) => match all.split_once('<') {
            Some((start, _)) if part.len() > start.len() && part.starts_with(start) => return None,
            _ => all.starts_with(part.as_str()),
        },
        ("endswith", [all, part]) => match all.rsplit_once('>') {
            Some((_, end)) if part.len() > end.len() && part.ends_with(end) => return None,
            _ => all.ends_with(part.as_str()),
        },
        ("contains", [all, part]) if all.contains(part.as_str()) || !all.contains('<') => {
            all.contains(part.as_str())
        }
        _ => return None,
    };
    Some(Said::Bool(yes))
}

/// Whether `expression` comes to something else for `event` than it would if a person like any other
/// started it: lit does so as `github-actions[bot]`.
pub fn minds(expression: &str, event: Event) -> bool {
    Reader::read(expression, event) != Reader::read(expression, Event::Plain(&event))
}

/// The expression that `text` is, if there is nothing else in it.
fn alone(text: &str) -> Option<&str> {
    let inner = text.trim().strip_prefix("${{")?.strip_suffix("}}")?;
    Some(inner).filter(|inner| !inner.contains("${{"))
}
/// Whether the condition of a job or a step holds for `event`, or None where that is open.
pub fn holds(condition: &str, event: Event) -> Option<bool> {
    let condition = alone(condition).unwrap_or(condition);
    // With text around it, GitHub takes it for that text.
    let mixed = condition.contains("${{");
    Reader::read(condition, event).holds().filter(|_| !mixed)
}
/// What a text with expressions in it, such as the name of a concurrency group, comes to in a batch.
pub fn in_batch(text: &str) -> String {
    comes_to(text, Event::Batch)
}
/// The same where `event` starts it.
pub fn comes_to(text: &str, event: Event) -> String {
    let mut parts = text.split("${{");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let (inner, after) = part.split_once("}}").unwrap_or((part, ""));
        out = out + &Reader::read(inner, event).shown() + after;
    }
    out.to_ascii_lowercase()
}
/// Whether such a text comes to the same in all jobs of one run: nothing in it is open but what the
/// run says of itself.
pub fn of_the_run(text: &str) -> bool {
    text.split('<').skip(1).all(|part| {
        let name = part.split('>').next().unwrap_or(part);
        let own = !matches!(name, "github.job" | "github.action" | "github.action_path");
        let one = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_');
        name == &OWN[1..OWN.len() - 1]
            || own && name.starts_with("github.") && name.chars().all(one)
    })
}
/// Whether one of the expressions in `text` comes to more for `one` than for `other`: to something
/// else, and not only to fewer of the same.
pub fn more_for(text: &str, one: Event, other: Event) -> bool {
    text.split("${{").skip(1).any(|part| {
        let inner = part.split_once("}}").map_or(part, |(inner, _)| inner);
        match (Reader::read(inner, one), Reader::read(inner, other)) {
            (Said::List(one), Said::List(other)) => one.iter().any(|item| !other.contains(item)),
            (one, other) => one != other,
        }
    })
}
/// Whether each batch has another group than the others, where `group` is what `in_batch` gave.
pub fn own_group(group: &str) -> bool {
    group.contains(&OWN.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    const PULL: Event = Event::Pull("main");
    const PUSH: Event = Event::Push("main");
    const LANDING: Event = Event::Landing("main");

    #[test]
    fn nothing_singles_out_a_plain_one() {
        let (pull, push) = (Event::Plain(&PULL), Event::Plain(&PUSH));
        for (condition, for_each) in [
            (
                "contains(github.event.pull_request.labels.*.name, 'slow')",
                [false, false],
            ),
            ("startsWith(github.head_ref, 'release-')", [false, false]),
            ("!startsWith(github.head_ref, 'release-')", [true, true]),
            ("github.head_ref == ''", [false, true]),
            ("github.head_ref", [true, false]),
            ("github.event.label.name == 'slow'", [false, false]),
            ("github.actor != 'dependabot[bot]'", [true, true]),
            (
                "contains(github.event.head_commit.message, '[full]')",
                [false, false],
            ),
        ] {
            let both = [holds(condition, pull), holds(condition, push)];
            assert_eq!(both, for_each.map(Some), "{condition}");
        }
        // lit lands none from a fork.
        let fork = "github.event.pull_request.head.repo.full_name != github.repository";
        assert_eq!(holds(fork, pull), Some(false));
    }
    #[test]
    fn a_condition_holds_as_github_reads_it() {
        let (yes, no) = (Some(true), Some(false));
        // For a pull request, a push to main, a start by lit after a landing, and a batch.
        for (condition, for_each) in [
            ("github.event_name == 'pull_request'", [yes, no, no, no]),
            (
                "${{ github.event_name != 'pull_request' }}",
                [no, yes, yes, yes],
            ),
            ("github.event_name == 'Push'", [no, yes, no, no]),
            ("github.ref == 'refs/heads/main'", [no, yes, yes, no]),
            (
                "github.ref_name == 'main' && github.event_name == 'push'",
                [no, yes, no, no],
            ),
            ("startsWith(github.ref, 'refs/tags/')", [no, no, no, no]),
            ("startsWith(github.ref, 'refs/heads/')", [no, yes, yes, yes]),
            (
                "startsWith(github.ref, 'refs/heads/lit/flight/next/')",
                [no, no, no, None],
            ),
            ("endsWith(github.ref, '/main')", [no, yes, yes, None]),
            ("contains(github.ref, 'release')", [None, no, no, None]),
            ("contains(github.ref, 'heads')", [None, yes, yes, yes]),
            ("github.ref_type == 'tag' || always()", [yes, yes, yes, yes]),
            // Nothing is equal to false, and to nothing else.
            (
                "github.event.pull_request.draft == false",
                [yes, yes, yes, yes],
            ),
            ("!github.event.pull_request.draft", [yes, yes, yes, yes]),
            (
                "github.event.pull_request.draft == 'false'",
                [no, no, no, no],
            ),
            ("github.event.pull_request", [yes, no, no, no]),
            (
                "github.event.pull_request.base.ref == 'main'",
                [yes, no, no, no],
            ),
            (
                "github.event.pull_request.head.repo.full_name == github.repository",
                [yes, no, no, no],
            ),
            (
                "github.event_name == 'push' || !github.event.pull_request.head.repo.fork",
                [yes, yes, yes, yes],
            ),
            (
                "github.event.pull_request.head.repo.owner.login != github.repository_owner",
                [no, yes, yes, yes],
            ),
            // A list is searched for one that is the same, and a text for a part of it.
            (
                "contains(fromJSON('[\"push\", \"Pull_Request\"]'), github.event_name)",
                [yes, yes, no, no],
            ),
            (
                "contains('[\"push\", \"pull_request_target\"]', github.event_name)",
                [yes, yes, no, no],
            ),
            (
                "contains(fromJSON('[\"pull_request_target\"]'), github.event_name)",
                [no, no, no, no],
            ),
            (
                "contains(fromJSON('[\"opened\", \"synchronize\"]'), github.event.action)",
                [None, no, no, no],
            ),
            ("contains(fromJSON('[1, true]'), '1')", [yes; 4]),
            ("contains(fromJSON('[{\"a\": 1}]'), 'a')", [None; 4]),
            ("fromJSON('false') || fromJSON('0')", [no; 4]),
            ("fromJSON('[]') && true", [yes; 4]),
            ("fromJSON(vars.LIST)", [None; 4]),
            ("fromJSON('no list')", [None; 4]),
            (
                "!(github.event_name == 'pull_request' && github.event.pull_request.draft)",
                [yes, yes, yes, yes],
            ),
            (
                "contains(github.event.pull_request.labels.*.name, 'e2e')",
                [None, no, no, no],
            ),
            (
                "contains(github.event.head_commit.message, '[skip]')",
                [no, None, no, no],
            ),
            (
                "github.base_ref == 'main' || github.head_ref == ''",
                [yes, yes, yes, yes],
            ),
            ("github.actor != 'dependabot[bot]'", [None, None, yes, yes]),
            ("github.actor == 'it''s'", [None, None, no, no]),
            ("github.repository == 'o/r'", [None, None, None, None]),
            // What is open counts where it settles something.
            (
                "needs.a.outputs.b == 'x' && github.event_name == 'push'",
                [no, None, no, no],
            ),
            (
                "needs.a.outputs.b == 'x' || github.event_name == 'push'",
                [None, yes, None, None],
            ),
            (
                "!cancelled() && (needs.a.result == 'success' || inputs.x)",
                [None, None, None, None],
            ),
            ("inputs.x && github.event_name", [no, no, None, None]),
            ("failure()", [no, no, no, no]),
            ("github.run_number > 5", [None, None, None, None]),
            ("github.run_attempt > 1", [no, no, no, no]),
            ("3 >= 3 && 2 < 10 && !(1 < 1)", [yes, yes, yes, yes]),
            ("github.pull_request.number || github.typo.ref", [no; 4]),
            (
                "needs.a.outputs['b'].c == 'x' || true",
                [yes, yes, yes, yes],
            ),
            ("true", [yes, yes, yes, yes]),
            ("1 == '1'", [yes, yes, yes, yes]),
            ("github.head_ref == 0 || 0", [no, yes, yes, yes]),
            (
                "github.event.pull_request.merged == false",
                [None, yes, yes, yes],
            ),
            (
                "github.event.pull_request.merged == 'false'",
                [None, no, no, no],
            ),
            // What does not read as an expression says nothing.
            ("github.event_name ==", [None; 4]),
            ("(github.event_name == 'push'", [None; 4]),
            ("'push", [None; 4]),
            ("f(", [None; 4]),
            ("a b", [None; 4]),
            ("", [None; 4]),
            ("${{ github.event_name == 'push' }} && true", [None; 4]),
        ] {
            let found = [PULL, PUSH, LANDING, Event::Batch].map(|event| holds(condition, event));
            assert_eq!(found, for_each, "{condition}");
        }
    }
    #[test]
    fn a_called_workflow_has_the_inputs_that_its_caller_gives() {
        let (yes, no) = (Some(true), Some(false));
        let pulled = "${{ github.event_name == 'pull_request' }}";
        for (kind, value, condition, for_each) in [
            ("boolean", Some("true"), "inputs.x", [yes, yes]),
            ("boolean", Some("false"), "inputs.x", [no, no]),
            ("string", Some("false"), "inputs.x", [yes, yes]),
            ("boolean", None, "inputs.x == false", [yes, yes]),
            ("string", None, "inputs.x == ''", [yes, yes]),
            ("number", Some("3"), "inputs.x > 2", [yes, yes]),
            ("number", None, "inputs.x", [no, no]),
            ("boolean", Some(pulled), "inputs.x", [yes, no]),
            ("string", Some(pulled), "inputs.x == 'true'", [yes, no]),
            (
                "string",
                Some("${{ github.head_ref || 'main' }}"),
                "inputs.X == 'main'",
                [None, yes],
            ),
            ("string", Some("a-${{ vars.B }}"), "inputs.x", [yes, yes]),
            ("string", Some("${{ vars.B }}"), "inputs.x", [None, None]),
            ("boolean", Some("maybe"), "inputs.x", [None, None]),
            // What it does not ask for is not there, and the rest is as it is for its caller.
            ("string", Some("a"), "inputs.other", [no, no]),
            (
                "string",
                Some("a"),
                "github.event_name == 'push'",
                [no, yes],
            ),
            ("string", Some("a"), "github.event.pull_request", [yes, no]),
        ] {
            let found = [PULL, PUSH].map(|event| {
                let mut given = Inputs::default();
                given.add("X", kind, value, event);
                holds(condition, Event::Called(&event, Some(&given)))
            });
            assert_eq!(found, for_each, "{kind} {value:?}: {condition}");
            // The one that this one calls has others.
            let inner = Event::Called(&PULL, Some(&Inputs::default()));
            let more = holds("inputs.x", Event::Called(&inner, None));
            assert_eq!(more, None);
        }
    }
    #[test]
    fn it_can_matter_who_starts_a_workflow() {
        for (expression, matters) in [
            ("github.actor != 'github-actions[bot]'", true),
            ("endsWith(github.triggering_actor, '[bot]')", true),
            ("github.actor == 'dependabot[bot]'", false),
            ("contains(fromJSON('[\"a\", \"b\"]'), github.actor)", false),
            ("github.event_name == 'push'", false),
        ] {
            assert_eq!(minds(expression, LANDING), matters, "{expression}");
        }
    }
    #[test]
    fn a_push_can_come_to_more() {
        let list = "${{ fromJSON(github.event_name == 'push' && '[\"a\", \"b\"]' || '[\"a\"]') }}";
        let objects =
            "${{ fromJSON(github.ref == 'refs/heads/main' && '[{\"os\": \"a\"}]' || '[]') }}";
        for (text, push, pull) in [
            (list, true, false),
            (objects, true, false),
            (
                "${{ github.event_name == 'push' && 'mac' || '' }}",
                true,
                true,
            ),
            ("${{ fromJSON(needs.plan.outputs.all) }}", false, false),
            ("${{ vars.OS }}, ${{ github.repository }}", false, false),
            ("['a', 'b']", false, false),
        ] {
            assert_eq!(more_for(text, PUSH, PULL), push, "{text}");
            assert_eq!(more_for(text, PULL, PUSH), pull, "{text}");
        }
    }
    #[test]
    fn a_text_of_the_run_is_the_same_in_all_its_jobs() {
        for (text, same) in [
            ("app", true),
            ("app-${{ github.sha }}", true),
            ("app-${{ github.run_id }}-${{ github.repository }}", true),
            ("app-${{ github.head_ref || github.ref_name }}", true),
            ("app-${{ github.job }}", false),
            ("app-${{ matrix.os }}", false),
            ("app-${{ github.sha }}-${{ runner.os }}", false),
            ("app-${{ steps.name.outputs.it }}", false),
        ] {
            assert_eq!(of_the_run(&in_batch(text)), same, "{text}");
        }
    }
    #[test]
    fn a_condition_holds_in_githubs_own_queue() {
        for (condition, there) in [
            ("github.event_name == 'merge_group'", Some(true)),
            ("github.event_name == 'pull_request'", Some(false)),
            ("github.event.merge_group", None),
            ("github.event.pull_request || github.head_ref", Some(false)),
            ("github.ref == 'refs/heads/main'", Some(false)),
            (
                "startsWith(github.ref, 'refs/heads/gh-readonly-queue/')",
                Some(true),
            ),
        ] {
            assert_eq!(holds(condition, Event::Queue("main")), there, "{condition}");
        }
    }
    #[test]
    fn a_concurrency_group_reads_as_a_batch_has_it() {
        let own = "lit-refs/heads/lit/flight/<of this batch>";
        for same in [
            "${{ github.workflow }}-${{ github.ref }}",
            "${{github.workflow}}-${{ github.head_ref || github.ref }}",
            "Lit-${{ github.event.pull_request.number || github.ref }}",
            "${{ github.workflow }}-${{ github.event_name == 'pull_request' && github.head_ref || github.ref }}",
            "${{ github.workflow }}-${{ github.event_name != 'push' && github.ref || 'x' }}",
            "${{ github.workflow }}-refs/heads/${{ !github.head_ref && github.ref_name }}",
        ] {
            assert_eq!(in_batch(same), own, "{same}");
            assert!(own_group(&in_batch(same)));
        }
        let run = "${{ github.workflow }}-${{ github.head_ref && github.ref || github.run_id }}";
        assert_eq!(in_batch(run), "lit-<github.run_id><of this batch>");
        for own in [
            "ci-${{ github.workflow_ref }}",
            "ci-${{ github.pull_request.number || github.run_id }}",
            "ci-${{ github.run_attempt > 1 && 'again' || github.run_number }}",
        ] {
            assert!(own_group(&in_batch(own)), "{own}");
        }
        for (shared, name) in [
            ("ci-${{ github.event.pull_request.number }}", "ci-"),
            (
                "ci-${{ github.ref == 'refs/heads/main' && 'main' || github.head_ref }}",
                "ci-",
            ),
            (
                "${{ inputs.ring }}-${{ github.repository }}",
                "<inputs.ring>-<github.repository>",
            ),
            ("lab", "lab"),
            ("${{ github.event_name == 'pull_request' }}", "false"),
            ("ci-${{ github.run_attempt }}", "ci-1"),
            (
                "x-${{ github.event.number }}-${{ github.run_attempt > 1 && github.sha || 'updates' }}",
                "x--updates",
            ),
            ("ci-${{ github.ref_protected }}", "ci-<github.ref_protected>"),
        ] {
            assert_eq!(in_batch(shared), name, "{shared}");
            assert!(!own_group(&in_batch(shared)));
        }
        let odd = in_batch("${{ format('{0}-{1}',  github.workflow, github.ref) }}");
        assert!(own_group(&odd) && odd.contains("format("), "{odd}");
    }
}
