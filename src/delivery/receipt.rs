//! A workflow can select an earlier revision when it runs. Keep GitHub's job
//! identity tied to the workflow head and test the selected source separately.
use super::{ahead, id, object, stamp, text, valid_oid, Client, Landing, Result, Timestamp, Value};
use crate::{json, sha256};
use std::io::{Cursor, Read};

const ARCHIVE_LIMIT: u64 = 256 * 1024;
const JSON_LIMIT: u64 = 64 * 1024;

pub(super) struct Record {
    pub sha: String,
    pub evidence: Value,
}

pub(super) enum Check {
    Verified(Record),
    Unconfirmed(&'static str),
}

fn read_receipt(bytes: &[u8]) -> Result<Value> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| "Invalid source receipt ZIP")?;
    if archive.len() != 1 || archive.has_duplicate_names() {
        return Err("Expected one source receipt file".into());
    }
    let file = archive
        .by_index(0)
        .map_err(|_| "Unreadable source receipt")?;
    let size = file.size();
    let name = file
        .name()
        .map_err(|_| "Invalid source receipt file name")?;
    if !file.is_file()
        || file.is_symlink()
        || !name.ends_with(".json")
        || name.contains(['/', '\\', '\0', ':'])
        || size > JSON_LIMIT
    {
        return Err("Expected one top-level JSON file of at most 64 KiB".into());
    }
    let mut data = String::new();
    file.take(size + 1)
        .read_to_string(&mut data)
        .map_err(|_| "Unreadable source receipt JSON")?;
    if data.len() as u64 != size {
        return Err("Inconsistent source receipt size".into());
    }
    json::parse_unique(&data).map_err(|_| "Invalid or ambiguous source receipt JSON".into())
}

fn decimal(value: &Value) -> Result<u64> {
    match value {
        Value::Number(s) | Value::String(s) => s
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0 && n.to_string() == *s)
            .ok_or_else(|| "Invalid source receipt identifier".into()),
        _ => Err("Invalid source receipt identifier".into()),
    }
}

pub(super) fn verify(
    client: &Client,
    root: &str,
    run: &Value,
    artifacts: &[Value],
    name: &str,
    end: Timestamp,
    landing: &Landing<'_>,
) -> Result<Check> {
    use Check::{Unconfirmed, Verified};
    let mut matches = artifacts.iter().filter(|a| text(a, "name") == Ok(name));
    let Some(artifact) = matches.next() else {
        return Ok(Unconfirmed("source receipt missing"));
    };
    if matches.next().is_some() {
        return Ok(Unconfirmed("ambiguous source receipt"));
    }
    let linked = artifact.field("workflow_run")?;
    let head = text(run, "head_sha")?;
    let started = stamp(run, "run_started_at")?;
    let when = stamp(artifact, "created_at")?;
    if started < stamp(run, "created_at")? || started > end {
        return Err("Inconsistent source receipt attempt times".into());
    }
    if artifact.field("expired")?.boolean()?
        || id(linked)? != id(run)?
        || text(linked, "head_sha")? != head
        || text(linked, "head_branch")? != landing.branch
        || when < started
        || when > end
    {
        return Ok(Unconfirmed(
            "source receipt outside this attempt or expired",
        ));
    }

    let key = id(artifact)?;
    let size = artifact.field("size_in_bytes")?.number()?;
    if key == 0 || !(1..=ARCHIVE_LIMIT).contains(&size) {
        return Err("Invalid source receipt ID or archive size".into());
    }
    let bytes = client
        .artifact_limited(&format!("{root}/actions/artifacts/{key}/zip"), size)
        .map_err(|_| "Cannot download source receipt")?;
    let digest = format!("sha256:{}", sha256::hex(&bytes));
    if bytes.len() as u64 != size || text(artifact, "digest")? != digest {
        return Err("Source receipt size or digest mismatch".into());
    }
    let receipt = read_receipt(&bytes)?;
    let source = text(&receipt, "sourceSha")?;
    if receipt.field("schemaVersion")? != &Value::from(1u64)
        || !valid_oid(source)
        || source.len() != head.len()
    {
        return Err("Invalid source receipt version or SHA".into());
    }
    if decimal(receipt.field("runId")?)? != id(run)?
        || decimal(receipt.field("runAttempt")?)? != run.field("run_attempt")?.number()?
        || text(&receipt, "ref")? != format!("refs/heads/{}", landing.branch)
        || receipt
            .get("releaseSha")
            .is_some_and(|v| v.string() != Ok(source))
    {
        return Ok(Unconfirmed("conflicting source receipt identity"));
    }

    // The caller already proved merge <= head. The endpoints need no more
    // queries. An interior selection needs BOTH edges, even on a merge DAG.
    if source != head
        && source != landing.sha
        && (head == landing.sha
            || !ahead(client, root, landing.sha, source)?
            || !ahead(client, root, source, head)?)
    {
        return Ok(Unconfirmed("source outside the merge to workflow history"));
    }
    Ok(Verified(Record {
        sha: source.to_owned(),
        evidence: object([
            ("artifact_id", key.into()),
            ("digest", digest.as_str().into()),
            ("created_at", artifact.field("created_at")?.clone()),
        ]),
    }))
}
