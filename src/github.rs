//! GitHub's JSON APIs, using the same credential order as the Python client.
use crate::json::{self, Value};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Counts the requests this process sent that may change something on GitHub (anything but a GET
/// or a GraphQL query). A caller that keeps a read can tell from it whether lit wrote since.
static WRITES: AtomicU64 = AtomicU64::new(0);

/// How many possibly-changing requests this process has sent so far.
pub fn writes() -> u64 {
    WRITES.load(Ordering::SeqCst)
}
use ureq::http::{Request, Uri};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::Agent;

/// Seconds to wait before each repeat of a read that GitHub could not answer.
const WAITS: [u64; 3] = [1, 2, 4];
/// Seconds after which a read stops asking, waits included.
const PATIENCE: u64 = 60;

pub struct Client {
    http: Agent,
    api: String,
    graphql_url: String,
    waits: &'static [u64],
}

/// Why GitHub gave no answer.
struct Failure {
    why: String,
    /// Asking again after at least this many seconds may help: GitHub could not be reached, a
    /// gateway in front of it failed, or it asked callers to slow down for a moment.
    again: Option<u64>,
}
impl Failure {
    fn passing(why: String) -> Self {
        Self {
            why,
            again: Some(0),
        }
    }
}
impl From<String> for Failure {
    fn from(why: String) -> Self {
        Self { why, again: None }
    }
}

fn env_value(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn credential(url: &str) -> Option<String> {
    if let Some(token) = env_value("GH_TOKEN").or_else(|| env_value("GITHUB_TOKEN")) {
        return Some(token);
    }
    let uri = url.parse::<Uri>().ok()?;
    let host = uri.host()?;
    let host = host.strip_prefix("api.").unwrap_or(host);
    let mut child = Command::new("git")
        .args(["credential", "fill"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let sent = write!(stdin, "protocol=https\nhost={host}\n\n");
    drop(stdin);
    let until = Instant::now() + Duration::from_secs(15);
    while child.try_wait().ok()?.is_none() {
        if sent.is_err() || Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let output = child.wait_with_output().ok()?;
    let credentials = std::str::from_utf8(&output.stdout).ok()?;
    let found = credentials
        .lines()
        .find_map(|s| s.strip_prefix("password=").filter(|p| !p.is_empty()));
    match found {
        Some(password) => Some(password.to_owned()),
        None => signed_in(host),
    }
}
/// The token of GitHub's own command line, for someone whose Git uses SSH and stores none.
fn signed_in(host: &str) -> Option<String> {
    let asked = Command::new("gh")
        .args(["auth", "token", "--hostname", host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let token = String::from_utf8(asked.stdout).ok()?.trim().to_owned();
    (asked.status.success() && !token.is_empty()).then_some(token)
}

impl Client {
    pub fn new() -> Self {
        let api = env_value("GITHUB_API_URL")
            .unwrap_or_else(|| "https://api.github.com".into())
            .trim_end_matches('/')
            .to_owned();
        let graphql_url =
            env_value("GITHUB_GRAPHQL_URL").unwrap_or_else(|| format!("{api}/graphql"));
        let config = Agent::config_builder()
            .http_status_as_error(false)
            // A repository that was renamed answers with a redirect.
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::SameHost)
            .timeout_global(Some(Duration::from_secs(60)))
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .build();
        Self {
            http: config.into(),
            api,
            graphql_url,
            waits: &WAITS,
        }
    }

    /// Asks until GitHub answers. A read changes nothing, so a passing failure is asked again, up to
    /// three times and for about a minute. A request that may change something is sent once: its
    /// reply can be lost after GitHub acted on it, so its caller reads what happened instead.
    fn patiently<T>(&self, ask: impl Fn() -> Result<T, Failure>) -> Result<T, String> {
        let began = Instant::now();
        let mut waits = self.waits.iter();
        loop {
            let failure = match ask() {
                Ok(answer) => return Ok(answer),
                Err(failure) => failure,
            };
            let wait = failure
                .again
                .and_then(|least| Some(least.max(*waits.next()?)))
                .filter(|wait| began.elapsed().as_secs() + wait <= PATIENCE);
            let Some(wait) = wait else {
                return Err(failure.why);
            };
            eprintln!("lit: {}; asking again in {wait}s", failure.why);
            if crate::parity::epoch().is_none() {
                std::thread::sleep(Duration::from_secs(wait));
            }
        }
    }

    fn request(&self, method: &str, url: &str, data: Option<String>) -> Result<Value, String> {
        let ask = || {
            let began = crate::trace::start();
            let result = self.send(method, url, data.as_deref());
            crate::trace::end(began, || {
                format!(
                    "{method} {}{}",
                    crate::trace::url_path(url),
                    if result.is_ok() { "" } else { " (failed)" }
                )
            });
            result
        };
        if method == "GET" {
            return self.patiently(ask);
        }
        WRITES.fetch_add(1, Ordering::SeqCst);
        ask().map_err(|f| f.why)
    }

    fn send(&self, method: &str, url: &str, data: Option<&str>) -> Result<Value, Failure> {
        let mut req = Request::builder()
            .uri(url)
            .method(method)
            .header("User-Agent", "lit")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(secret) = credential(url) {
            req = req.header("Authorization", format!("Bearer {secret}"));
        }
        if data.is_some() {
            req = req.header("Content-Type", "application/json");
        }
        let req = req
            .body(data.unwrap_or_default().to_owned())
            .map_err(|e| e.to_string())?;
        let mut response = self
            .http
            .run(req)
            .map_err(|e| Failure::passing(format!("could not reach GitHub: {e}")))?;
        let status = response.status();
        let slow_down = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()?.trim().parse().ok());
        let raw = response
            .body_mut()
            .with_config()
            .limit(128 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| Failure::passing(e.to_string()))?;
        if !status.is_success() {
            let parsed = json::parse(&raw).ok();
            let message = parsed
                .as_ref()
                .and_then(|p| p.get("message"))
                .and_then(|p| p.string().ok())
                .or_else(|| status.canonical_reason())
                .unwrap_or("request failed");
            return Err(Failure {
                why: format!("GitHub {}: {message}", status.as_u16()),
                again: match status.as_u16() {
                    500 | 502 | 503 | 504 => Some(slow_down.unwrap_or(0)),
                    403 | 429 => slow_down,
                    _ => None,
                },
            });
        }
        if raw.trim().is_empty() {
            Ok(Value::Null)
        } else {
            Ok(json::parse(&raw)?)
        }
    }

    /// A client whose every request fails at once, for tests that must not reach GitHub.
    #[cfg(test)]
    pub fn unreachable() -> Self {
        Self {
            api: "http://127.0.0.1:9".into(),
            graphql_url: "http://127.0.0.1:9/graphql".into(),
            waits: &[],
            ..Self::new()
        }
    }
    pub fn get(&self, path: &str) -> Result<Value, String> {
        self.request("GET", &format!("{}/{}", self.api, path), None)
    }
    pub fn artifact(&self, location: &str) -> Result<Vec<u8>, String> {
        self.artifact_limited(location, 256 * 1024 * 1024)
    }
    pub fn artifact_limited(&self, location: &str, limit: u64) -> Result<Vec<u8>, String> {
        self.patiently(|| self.download(location, limit))
    }
    fn download(&self, location: &str, limit: u64) -> Result<Vec<u8>, Failure> {
        let base = format!("{}/", self.api);
        let url = if location.starts_with(&base) {
            location.to_owned()
        } else if !location.contains("://") && !location.starts_with("//") {
            format!("{base}{}", location.trim_start_matches('/'))
        } else {
            return Err("Unexpected GitHub artifact URL".to_owned().into());
        };
        let mut req = self
            .http
            .get(&url)
            .header("User-Agent", "lit")
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = credential(&url) {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        // Strip credentials on every redirect, including GitHub's signed storage URL.
        let mut response = req
            .config()
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
            .build()
            .call()
            .map_err(|e| Failure::passing(e.to_string()))?;
        if !response.status().is_success() {
            let why = format!("GitHub artifact: {}", response.status());
            return Err(if response.status().is_server_error() {
                Failure::passing(why)
            } else {
                why.into()
            });
        }
        response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|e| Failure::passing(e.to_string()))
    }
    pub fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        self.request(
            "POST",
            &format!("{}/{}", self.api, path),
            Some(json::pretty(&body)),
        )
    }
    pub fn put(&self, path: &str, body: Value) -> Result<Value, String> {
        self.request(
            "PUT",
            &format!("{}/{}", self.api, path),
            Some(json::pretty(&body)),
        )
    }
    pub fn delete(&self, path: &str) -> Result<Value, String> {
        self.request("DELETE", &format!("{}/{}", self.api, path), None)
    }
    pub fn patch(&self, path: &str, body: Value) -> Result<Value, String> {
        self.request(
            "PATCH",
            &format!("{}/{}", self.api, path),
            Some(json::pretty(&body)),
        )
    }

    pub fn pages(&self, path: &str) -> Result<Vec<Value>, String> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut rows = Vec::new();
        for page in 1.. {
            let response = self.get(&format!("{path}{sep}per_page=100&page={page}"))?;
            let Value::Array(found) = response else {
                return Err("Expected a GitHub list".into());
            };
            let complete = found.len() < 100;
            rows.extend(found);
            if complete {
                break;
            }
        }
        Ok(rows)
    }

    /// Whether GitHub's own merge queue is on for a branch, or None if this token may not ask. The
    /// rules of the branch do not list a queue that came with classic branch protection.
    pub fn merge_queue(&self, repository: &str, branch: &str) -> Option<bool> {
        let q = "query($owner:String!,$repo:String!,$branch:String!){repository(owner:$owner,name:$repo){mergeQueue(branch:$branch){id}}}";
        let (owner, name) = repository.split_once('/')?;
        let vars = json::object([
            ("owner", owner.into()),
            ("repo", name.into()),
            ("branch", branch.into()),
        ]);
        let found = self.graphql(q, vars).ok()?;
        let queue = found.get("data")?.get("repository")?.get("mergeQueue")?;
        Some(queue.truthy())
    }

    pub fn graphql(&self, query: &str, variables: Value) -> Result<Value, String> {
        self.graphql_as(query, variables, false, false)
    }
    /// `parts`: its caller can ask for less at once, so it is not repeated as it is where that was too
    /// much for GitHub. `gone`: something that it names may not exist any more, and comes back as null.
    pub fn graphql_as(
        &self,
        query: &str,
        variables: Value,
        parts: bool,
        gone: bool,
    ) -> Result<Value, String> {
        let body = json::pretty(&json::object([
            ("query", query.into()),
            ("variables", variables),
        ]));
        let ask = || {
            let began = crate::trace::start();
            let result = self.send("POST", &self.graphql_url, Some(&body));
            crate::trace::end(began, || format!("graphql {}", graphql_field(query)));
            let result = result?;
            let errors = match result.get("errors") {
                Some(Value::Array(errors)) if !(gone && errors.iter().all(missing)) => errors,
                _ => return Ok(result),
            };
            if errors.is_empty() {
                return Ok(result);
            }
            let why = errors
                .iter()
                .map(|e| {
                    e.get("message")
                        .and_then(|v| v.string().ok())
                        .unwrap_or("GraphQL error")
                })
                .collect::<Vec<_>>()
                .join("; ");
            // GitHub answers a query that took too long with this sentence and status 200.
            Err(if why.starts_with("Something went wrong while executing") {
                Failure::passing(why)
            } else {
                why.into()
            })
        };
        if query.trim_start().starts_with("query") || query.trim_start().starts_with('{') {
            return self.patiently(|| {
                ask().map_err(|mut failure| {
                    failure.again = failure.again.filter(|_| !(parts && too_long(&failure.why)));
                    failure
                })
            });
        }
        WRITES.fetch_add(1, Ordering::SeqCst);
        ask().map_err(|f| f.why)
    }
}
/// Whether an error only says that something in the repository is not there. For the repository itself
/// the path has one step.
fn missing(error: &Value) -> bool {
    let path = error.get("path").and_then(|p| p.array().ok());
    error.get("type").and_then(|t| t.string().ok()) == Some("NOT_FOUND")
        && path.is_some_and(|p| p.len() > 1)
}
/// Whether GitHub gave up on a query: after about ten seconds, or because it wants too much at once.
pub fn too_long(why: &str) -> bool {
    let signs = [
        "GitHub 502",
        "GitHub 504",
        "Something went wrong while executing",
    ];
    signs.iter().any(|sign| why.starts_with(sign)) || why.contains("esource limits")
}

/// The first field a GraphQL document selects, to name it in a trace.
fn graphql_field(query: &str) -> &str {
    let after = query.split_once('{').map_or("", |(_, r)| r).trim_start();
    let end = after
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(after.len());
    &after[..end]
}

#[cfg(test)]
mod tests {
    use super::graphql_field;

    #[test]
    fn graphql_field_names_the_first_selection() {
        assert_eq!(
            graphql_field("mutation($pr:ID!){disablePullRequestAutoMerge(input:{pullRequestId:$pr}){clientMutationId}}"),
            "disablePullRequestAutoMerge"
        );
        assert_eq!(
            graphql_field("query { repository(owner:\"o\") { id } }"),
            "repository"
        );
        assert_eq!(graphql_field("nothing"), "");
    }
}
