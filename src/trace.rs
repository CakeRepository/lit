//! Opt-in timing for GitHub requests and Git commands. Set LIT_TRACE to a non-empty value other
//! than 0 or false and each one prints how long it took to stderr, so a slow pass shows where its
//! time went. Off by default; nothing about the work changes either way.
use std::sync::OnceLock;
use std::time::Instant;

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LIT_TRACE").is_ok_and(|v| {
            let v = v.trim().to_ascii_lowercase();
            !v.is_empty() && v != "0" && v != "false"
        })
    })
}

/// Starts a span when tracing is on.
pub fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

/// Ends a span begun with [`start`], naming what ran.
pub fn end(began: Option<Instant>, what: impl FnOnce() -> String) {
    if let Some(t) = began {
        eprintln!("lit trace: {:>6} ms {}", t.elapsed().as_millis(), what());
    }
}

/// The part of a URL worth printing: its path, without the query string or host.
pub fn url_path(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let path = rest.find('/').map_or("/", |i| &rest[i..]);
    path.split(['?', '#']).next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::url_path;

    #[test]
    fn url_path_drops_host_and_query() {
        assert_eq!(
            url_path("https://api.github.com/repos/o/r/issues?labels=x&page=1"),
            "/repos/o/r/issues"
        );
        assert_eq!(url_path("https://api.github.com/graphql"), "/graphql");
        assert_eq!(url_path("https://api.github.com"), "/");
    }
}
