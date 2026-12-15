//! Estimate elapsed time from the oldest visible PR commit, including side branches.
//! A committer date is repository metadata, never proof of a workstation event.
use super::{elapsed, object, stamp, text, valid_oid, Client, Result, Timestamp, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn measure(
    client: &Client,
    pull: &str,
    pr: &Value,
    merged: Timestamp,
    green: Option<Timestamp>,
    delivered: Option<Timestamp>,
) -> Result<Value> {
    let head = text(pr.field("head")?, "sha")?;
    let count = pr.field("commits")?.number()?;
    // GitHub's pull commits endpoint stops at 250. Never report a partial clock.
    if !valid_oid(head) || !(1..=250).contains(&count) {
        return Err("Expected a PR head and 1 to 250 source commits".into());
    }
    let mut rows = Vec::new();
    for page in 1..=3 {
        let response = client.get(&format!("{pull}/commits?per_page=100&page={page}"))?;
        let batch = response.array()?;
        if batch.len() > 100 || rows.len() + batch.len() > count as usize {
            return Err("Unexpected PR commit count".into());
        }
        rows.extend_from_slice(batch);
        if batch.len() < 100 {
            break;
        }
    }
    if rows.len() != count as usize {
        return Err("Incomplete PR commit listing".into());
    }
    let times = commit_times(head, &rows)?;
    let oldest = *times.values().min().ok_or("Missing source commits")?;
    let latest = times[head];
    if latest > green.unwrap_or(merged) {
        return Err("PR head postdates trusted green or merge".into());
    }
    let earliest = times
        .iter()
        .filter(|(_, date)| **date == oldest)
        .map(|(&sha, _)| Value::from(sha))
        .collect();
    let until = |start, end: Option<Timestamp>| match end {
        Some(t) => elapsed(start, t),
        None => Ok(Value::Null),
    };
    let mut clock = object([
        ("basis", "pr_committer_dates".into()),
        ("commit_count", count.into()),
        ("earliest_commits", Value::Array(earliest)),
        ("earliest_committed_at", Value::String(oldest.to_string())),
        ("head_sha", head.into()),
        ("head_committed_at", Value::String(latest.to_string())),
        ("earliest_to_head_seconds", elapsed(oldest, latest)?),
        ("earliest_to_trusted_green_seconds", until(oldest, green)?),
        ("earliest_to_merge_seconds", elapsed(oldest, merged)?),
        (
            "earliest_to_job_completion_seconds",
            until(oldest, delivered)?,
        ),
    ]);
    // The PR can be older than every commit left after a rewrite. Keep the
    // server's window separate from editable Git dates, even for a draft.
    // Older recordings can lack created_at. A supplied timestamp must be valid.
    if let (Some(_), Value::Object(fields)) = (pr.get("created_at"), &mut clock) {
        let opened = stamp(pr, "created_at")?;
        fields.insert(
            "pull_request".into(),
            object([
                ("opened_at", Value::String(opened.to_string())),
                ("open_to_merge_seconds", elapsed(opened, merged)?),
                ("open_to_job_completion_seconds", until(opened, delivered)?),
                (
                    "seconds_before_earliest_commit",
                    elapsed(opened, oldest.max(opened))?,
                ),
            ]),
        );
    }
    Ok(clock)
}

fn commit_times<'a>(head: &str, rows: &'a [Value]) -> Result<BTreeMap<&'a str, Timestamp>> {
    let valid =
        |id: &str| valid_oid(id) && id.len() == head.len() && !id.bytes().all(|b| b == b'0');
    let mut times = BTreeMap::new();
    let mut parents = BTreeMap::new();
    let mut children = BTreeMap::new();
    for row in rows {
        let sha = text(row, "sha")?;
        let date = stamp(row.field("commit")?.field("committer")?, "date")?;
        if !valid(sha) || times.insert(sha, date).is_some() {
            return Err("Invalid or duplicate PR commit".into());
        }
        let mut ids = BTreeSet::new();
        for parent in row.field("parents")?.array()? {
            let id = text(parent, "sha")?;
            if !valid(id) || !ids.insert(id) {
                return Err("Invalid or duplicate PR commit parent".into());
            }
            *children.entry(id).or_insert(0usize) += 1;
        }
        parents.insert(sha, ids);
    }

    // Peel the graph from its sole tip. Dates can tie and the API need not return
    // a topological order. Parents outside the listing are normal base history.
    if !times.contains_key(head) || children.contains_key(head) {
        return Err("Expected the PR head at the tip of its commits".into());
    }
    let mut pending = vec![head];
    let mut seen = 0;
    while let Some(sha) = pending.pop() {
        seen += 1;
        for &id in &parents[sha] {
            let Some(date) = times.get(id) else { continue };
            if date > &times[sha] {
                return Err("PR parent postdates its child".into());
            }
            let remaining = children.get_mut(id).ok_or("Missing PR edge")?;
            *remaining -= 1;
            if *remaining == 0 {
                pending.push(id);
            }
        }
    }
    if seen != rows.len() {
        return Err("Disconnected or cyclic PR commit history".into());
    }
    Ok(times)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_three_commit_graph_with_tied_dates_matches_transitive_closure() {
        let names = ["a", "b", "c"].map(|letter| letter.repeat(40));
        let committer = object([("date", "2026-01-01T00:00:00Z".into())]);
        for graph in 0..512 {
            let mut reachable = [[false; 3]; 3];
            let mut rows = Vec::new();
            for (i, sha) in names.iter().enumerate() {
                let mut edges = Vec::new();
                for (j, parent) in names.iter().enumerate() {
                    if graph & (1 << (3 * i + j)) != 0 {
                        reachable[i][j] = true;
                        edges.push(object([("sha", parent.as_str().into())]));
                    }
                }
                rows.push(object([
                    ("sha", sha.as_str().into()),
                    ("commit", object([("committer", committer.clone())])),
                    ("parents", Value::Array(edges)),
                ]));
            }
            for k in 0..3 {
                for i in 0..3 {
                    for j in 0..3 {
                        reachable[i][j] |= reachable[i][k] && reachable[k][j];
                    }
                }
            }
            let acyclic = (0..3).all(|i| !reachable[i][i]);
            let connected = reachable[0][1] && reachable[0][2];
            assert_eq!(
                commit_times(&names[0], &rows).is_ok(),
                acyclic && connected,
                "graph {graph:09b}"
            );
        }
    }
}
