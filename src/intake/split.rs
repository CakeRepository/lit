use super::*;
use std::io::{Cursor, Read};
pub(super) fn counts(red: Option<&Value>) -> Result<(f64, f64)> {
    let Some(v) = red.filter(|v| v.truthy()) else {
        return Ok((0., 0.));
    };
    let [r, t] = v.array()? else {
        return Err("Invalid red share".into());
    };
    Ok((number(r)?, number(t)?))
}
pub(super) fn counted(row: &Value, returned: usize, tested: usize) -> Result<Value> {
    if tested == 0 {
        return Ok(row.clone());
    }
    let (r, t) = counts(row.get("red"))?;
    let rounded =
        |v: f64| Value::Number(format!("{:?}", format!("{v:.4}").parse::<f64>().unwrap()));
    with(
        row,
        "red",
        Value::Array(vec![
            rounded(r * 0.8 + returned as f64),
            rounded(t * 0.8 + tested as f64),
        ]),
    )
}
pub(super) fn limit(limit: Limit, red: Option<&Value>) -> Result<Option<usize>> {
    Ok(match limit {
        Limit::Fixed(n) => Some(n),
        Limit::All => None,
        Limit::Auto => {
            let (r, t) = counts(red)?;
            let p = ((r + 0.1) / (t + 5.)).clamp(1. / 256., 0.5);
            Some(1usize << (((1. - p) / p).log2().floor() as u32).min(7))
        }
    })
}
/// What the plan line says about the size limit, and where it came from.
pub(super) fn limit_note(limit: Limit, red: Option<&Value>) -> Result<String> {
    Ok(match limit {
        Limit::All => "no batch limit".to_owned(),
        Limit::Fixed(n) => format!("max-batch {n}"),
        Limit::Auto => {
            let (r, t) = counts(red)?;
            format!(
                "auto limit {} from a recent red share of {:.2}",
                self::limit(limit, red)?.unwrap_or(0),
                (r + 0.1) / (t + 5.)
            )
        }
    })
}
type Split = (Vec<Member>, Vec<Value>, String);
/// A split plus the failing test files it was decided from.
type Blamed = (Vec<Member>, Vec<Value>, String, Vec<String>);
/// The two halves of `m`, or the one PR it is, as groups to test ahead of `rest`.
pub(super) fn apart(m: &[Member], mut rest: Vec<Value>) -> Vec<Value> {
    let (a, b) = m.split_at(m.len() / 2);
    let halves = [a, b].into_iter().filter(|g| !g.is_empty());
    let mut groups: Vec<_> = halves.map(rows).collect();
    groups.append(&mut rest);
    groups
}
fn halves(m: &[Member], rest: Vec<Value>, why: String) -> Split {
    (vec![], apart(m, rest), why)
}
fn select(v: &Value, m: &[Member]) -> Result<Vec<Member>> {
    let lookup = m
        .iter()
        .map(|(n, h)| (n.to_string(), (*n, h)))
        .collect::<BTreeMap<_, _>>();
    v.array()?
        .iter()
        .map(|s| {
            let (n, h) = lookup
                .get(s.string()?)
                .ok_or("Missing source in blame verdict")?;
            Ok((*n, (*h).clone()))
        })
        .collect()
}
/// The members of `groups` as one round, or as rounds of at most `limit` once the cause that
/// kept them apart has left: a member is not repeated, and the order is kept.
pub(super) fn pool(groups: &[Value], limit: Option<usize>) -> Result<Vec<Value>> {
    let mut seen = BTreeSet::new();
    let mut all = Vec::new();
    for g in groups {
        for m in members(g)? {
            if seen.insert(m.0) {
                all.push(m);
            }
        }
    }
    let size = limit.unwrap_or(all.len()).max(1);
    Ok(all.chunks(size).map(rows).collect())
}
fn numbers(m: &[Member]) -> String {
    m.iter()
        .map(|(n, _)| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}
/// Who leaves a failed batch and which groups retry. Blame sends back every source that is
/// the only one a failing test could have seen, halves the sources still in doubt, and clears
/// the rest: they leave isolation and board the next ordinary batch. Once a source is sent
/// back, the groups left by earlier failures retry as one round (at most `limit`), since that
/// source may be what split them.
fn choose(
    m: &[Member],
    rest: Vec<Value>,
    failed: Map,
    changed: BTreeMap<String, Vec<String>>,
    limit: Option<usize>,
) -> Result<Split> {
    if failed.is_empty() || changed.is_empty() {
        return Ok(halves(m, rest, "no receipts or chain: halving".into()));
    }
    let verdict = crate::reports::verdict(failed, &changed)?;
    let action = verdict.field("action")?.string()?;
    if action != "eject" && action != "bisect" {
        return Ok(halves(m, rest, format!("blame: {action}, halving")));
    }
    let remove = select(verdict.field("eject")?, m)?;
    let doubt = select(verdict.field("bisect")?, m)?;
    let keep = select(verdict.field("keep")?, m)?;
    let mut groups = Vec::new();
    if !doubt.is_empty() {
        let (a, b) = doubt.split_at((doubt.len() / 2).max(1));
        groups.push(rows(a));
        if !b.is_empty() {
            groups.push(rows(b));
        }
    }
    if remove.is_empty() {
        groups.extend(rest);
    } else {
        groups.extend(pool(&rest, limit)?);
    }
    let mut why = Vec::new();
    if !remove.is_empty() {
        why.push(format!("blame names {}", numbers(&remove)));
    }
    if !doubt.is_empty() {
        why.push(format!("blame suspects {}", numbers(&doubt)));
    }
    if !keep.is_empty() {
        why.push(format!("clears {} for the next batch", numbers(&keep)));
    }
    Ok((remove, groups, why.join("; ")))
}
/// How many of `m` this split decided: those it sent back or cleared, not those still in a
/// group that retries.
pub(super) fn decided(m: &[Member], pending: &[Value]) -> Result<usize> {
    let mut waiting = BTreeSet::new();
    for g in pending {
        waiting.extend(members(g)?.into_iter().map(|(n, _)| n));
    }
    Ok(m.iter().filter(|(n, _)| !waiting.contains(n)).count())
}
fn receipts(client: &Client, repository: &str, run: &str) -> Result<Map> {
    let endpoint = format!("repos/{repository}/actions/runs/{run}/artifacts");
    let mut records = BTreeMap::new();
    for page in 1.. {
        let response = client.get(&format!("{endpoint}?per_page=100&page={page}"))?;
        let artifacts = response.field("artifacts")?.array()?;
        for a in artifacts {
            let name = a.field("name")?.string()?;
            if a.get("expired").is_some_and(Value::truthy)
                || !(name.starts_with("validation-timings-") || name.starts_with("lit-"))
            {
                continue;
            }
            let bytes = client.artifact(a.field("archive_download_url")?.string()?)?;
            let mut archive =
                zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
            let mut expanded = 0u64;
            for i in 0..archive.len() {
                let file = archive.by_index(i).map_err(|e| e.to_string())?;
                let path = file
                    .enclosed_name()
                    .ok_or("Artifact path outside its directory")?;
                if path.extension().is_none_or(|s| s != "json") {
                    continue;
                }
                expanded = expanded.saturating_add(file.size());
                if expanded > 256 * 1024 * 1024 {
                    return Err("Receipt archive exceeds the read limit".into());
                }
                let mut raw = Vec::new();
                let size = file.size();
                file.take(size.saturating_add(1))
                    .read_to_end(&mut raw)
                    .map_err(|e| e.to_string())?;
                if raw.len() as u64 != size {
                    return Err("Incomplete artifact member".into());
                }
                if let Ok(row) = crate::json_paths::parse(&raw) {
                    if row.get("job").is_some() {
                        if let Some(Value::Object(failed)) = row.get("failed_reads") {
                            records.insert((name.to_owned(), path), failed.clone());
                        }
                    }
                }
            }
        }
        if artifacts.len() < 100 {
            break;
        }
    }
    Ok(records.into_values().flatten().collect())
}
/// Ids of the completed runs of batch `n`'s newest merge group, oldest first. A batch that
/// fails in the merge queue keeps its fast PR status, and the run behind that status never
/// ran the full suites, so the receipts of the failing tests are only among these runs.
pub(super) fn queue_runs(rows: &[Value], branch: &str, n: u64, group: Option<&str>) -> Vec<String> {
    let prefix = format!("gh-readonly-queue/{branch}/pr-{n}-");
    let done: Vec<(&str, u64, &str)> = rows
        .iter()
        .filter(|r| {
            string(r, "head_branch").is_some_and(|b| b.starts_with(&prefix))
                && match group {
                    Some(sha) => {
                        string(r, "head_sha") == Some(sha)
                            && r.get("run_attempt").and_then(|v| v.number().ok()) == Some(1)
                    }
                    None => string(r, "status") == Some("completed"),
                }
        })
        .filter_map(|r| {
            Some((
                string(r, "created_at").unwrap_or(""),
                r.get("id")?.number().ok()?,
                string(r, "head_sha")?,
            ))
        })
        .collect();
    let Some(&(_, _, newest)) = done.iter().max_by_key(|(t, id, _)| (*t, *id)) else {
        return vec![];
    };
    let mut ids: Vec<u64> = done
        .iter()
        .filter(|(_, _, h)| *h == newest)
        .map(|(_, id, _)| *id)
        .collect();
    ids.sort_unstable();
    ids.iter().map(u64::to_string).collect()
}
impl Intake<'_> {
    pub(super) fn blame(
        &self,
        n: u64,
        row: &Value,
        m: &[Member],
        trusted: Option<&Value>,
        group: Option<&str>,
        remaining: Vec<Value>,
    ) -> Result<Blamed> {
        let measured = (|| -> Result<(Map, BTreeMap<String, Vec<String>>)> {
            let head = row.field("tip")?.string()?;
            let base = row.field("base")?.string()?;
            let chain = self.repo.text(
                &[
                    "rev-list",
                    "--first-parent",
                    "--reverse",
                    "--parents",
                    &format!("{base}..{head}"),
                ],
                None,
            )?;
            let steps = chain
                .lines()
                .map(|l| l.split_whitespace().collect::<Vec<_>>())
                .collect::<Vec<_>>();
            if steps.len() != m.len() || steps.iter().any(|s| s.len() < 2) {
                return Ok((Map::new(), BTreeMap::new()));
            }
            let mut changed = BTreeMap::new();
            for ((n, _), step) in m.iter().zip(steps) {
                let list = crate::merge::path_changes(&self.repo, step[1], step[0])?;
                changed.insert(
                    n.to_string(),
                    list.iter()
                        .map(|b| crate::json_paths::path_key(b))
                        .collect(),
                );
            }
            Ok((self.failed_reads(n, trusted, group), changed))
        })();
        let (failed, changed) = measured.unwrap_or_else(|e| {
            println!("Blame unavailable: {e}");
            (Map::new(), BTreeMap::new())
        });
        let tests = failed.keys().cloned().collect();
        let limit = limit(self.limit, row.get("red"))?;
        let (remove, pending, why) = choose(m, remaining, failed, changed, limit)?;
        Ok((remove, pending, why, tests))
    }
    /// The failing test files, with what each read, from the receipts of batch `n`'s newest
    /// merge group, or of the run behind its PR status. Empty when the runs kept no receipts.
    /// A batch of lit's own queue has no merge group, and no number here.
    pub(super) fn failed_reads(&self, n: u64, trusted: Option<&Value>, group: Option<&str>) -> Map {
        let listing = (n > 0).then(|| {
            self.src.client.get(&format!(
                "repos/{}/actions/runs?event=merge_group&per_page=100",
                self.src.repository
            ))
        });
        let mut runs = listing
            .and_then(|l| l.ok())
            .and_then(|l| {
                l.get("workflow_runs")
                    .and_then(|w| w.array().ok())
                    .map(|w| queue_runs(w, self.src.branch, n, group))
            })
            .unwrap_or_default();
        if runs.is_empty() && group.is_none() {
            if let Some(id) = trusted
                .and_then(|v| string(v, "targetUrl"))
                .and_then(|u| guard::run_id(self.src.repository, u))
            {
                runs.push(id.to_owned());
            }
        }
        let mut failed = Map::new();
        for id in &runs {
            failed.extend(receipts(self.src.client, self.src.repository, id).unwrap_or_default());
        }
        failed
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receipts_come_from_the_newest_merge_group_of_the_batch() {
        let run = |id: u64, branch: &str, sha: &str, status: &str, at: &str| {
            crate::json::parse(&format!(r#"{{"id":{id},"head_branch":"{branch}","head_sha":"{sha}","status":"{status}","created_at":"{at}"}}"#)).unwrap()
        };
        let rows = vec![
            run(
                7,
                "gh-readonly-queue/main/pr-12-aaa",
                "old",
                "completed",
                "2026-01-01T10:00:00Z",
            ),
            run(
                9,
                "gh-readonly-queue/main/pr-12-bbb",
                "new",
                "completed",
                "2026-01-01T11:00:00Z",
            ),
            run(
                8,
                "gh-readonly-queue/main/pr-12-bbb",
                "new",
                "completed",
                "2026-01-01T11:00:00Z",
            ),
            run(
                10,
                "gh-readonly-queue/main/pr-12-bbb",
                "new",
                "in_progress",
                "2026-01-01T11:00:00Z",
            ),
            run(
                11,
                "gh-readonly-queue/main/pr-120-ccc",
                "x",
                "completed",
                "2026-01-01T12:00:00Z",
            ),
            run(
                12,
                "gh-readonly-queue/dev/pr-12-ddd",
                "y",
                "completed",
                "2026-01-01T12:00:00Z",
            ),
        ];
        assert_eq!(queue_runs(&rows, "main", 12, None), vec!["8", "9"]);
        assert!(queue_runs(&rows, "main", 13, None).is_empty());
    }
    #[test]
    fn the_plan_line_says_where_the_size_came_from() {
        let none = limit_note(Limit::Auto, None).unwrap();
        assert_eq!(none, "auto limit 32 from a recent red share of 0.02");
        let one_red = counted(&Value::Object(Map::new()), 1, 1).unwrap();
        assert_eq!(
            limit_note(Limit::Auto, one_red.get("red")).unwrap(),
            "auto limit 4 from a recent red share of 0.18"
        );
        assert_eq!(limit_note(Limit::Fixed(8), None).unwrap(), "max-batch 8");
        assert_eq!(limit_note(Limit::All, None).unwrap(), "no batch limit");
    }
    #[test]
    fn one_red_leaves_auto_at_four_and_it_takes_most_prs_red_to_reach_one() {
        for tested in 1..=3 {
            let row = counted(&Value::Object(Map::new()), 1, tested).unwrap();
            assert!(limit(Limit::Auto, row.get("red")).unwrap().unwrap() >= 4);
        }
        let row = counted(&Value::Object(Map::new()), 3, 3).unwrap();
        assert_eq!(limit(Limit::Auto, row.get("red")).unwrap(), Some(1));
    }
    #[test]
    fn fresh_size_and_decayed_returns() {
        let row = Value::Object(Map::new());
        assert_eq!(limit(Limit::Auto, None).unwrap(), Some(32));
        let row = counted(&row, 1, 5).unwrap();
        assert_eq!(limit(Limit::Auto, row.get("red")).unwrap(), Some(8));
        let row = counted(&row, 0, 20).unwrap();
        assert_eq!(
            row.get("red"),
            Some(&Value::Array(vec![
                Value::Number("0.8".into()),
                Value::Number("24.0".into())
            ]))
        );
    }
}
