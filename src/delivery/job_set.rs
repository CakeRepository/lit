//! Require all named jobs within one run attempt. Do not combine per-job minima.
use super::{
    current_job_span, elapsed, id, object, stamp, step_evidence, unique_job, Args, Observation,
    Result, Timestamp, Value,
};
use std::collections::BTreeMap;

pub(super) type Requirements<'a> = BTreeMap<&'a str, Vec<&'a str>>;

pub(super) fn parse<'a>(
    args: &Args<'a>,
    primary: &str,
    parallel: Option<(&str, &str)>,
) -> Result<Requirements<'a>> {
    let mut jobs = BTreeMap::new();
    if args.has("--verify-job") && args.all("--job").len() != 1 {
        return Err("Expected one primary --job".into());
    }
    for &name in args.all("--verify-job") {
        if name.trim().is_empty()
            || name.contains('=')
            || name == primary
            || parallel.is_some_and(|(prep, gate)| name == prep || name == gate)
            || jobs.insert(name, Vec::new()).is_some()
        {
            return Err("Expected distinct job names without '=' for --verify-job".into());
        }
    }
    for spec in args.all("--verify-step") {
        let (job, step) = spec
            .split_once('=')
            .ok_or("Expected --verify-step JOB=STEP")?;
        let steps = jobs
            .get_mut(job)
            .ok_or("Expected --verify-step to name a --verify-job")?;
        if step.trim().is_empty() || steps.contains(&step) {
            return Err("Expected distinct, nonempty --verify-step names per job".into());
        }
        steps.push(step);
    }
    Ok(jobs)
}

pub(super) fn describe(required: &Requirements<'_>) -> Value {
    Value::Object(
        required
            .iter()
            .map(|(&name, steps)| {
                let rows = steps.iter().copied().map(Value::from).collect();
                (name.to_owned(), Value::Array(rows))
            })
            .collect(),
    )
}

pub(super) fn measure(
    required: &Requirements<'_>,
    run: &Value,
    jobs: &[Value],
    merged: Timestamp,
    primary_end: Timestamp,
) -> Result<Observation> {
    // An unnamed row could hide a second match, even if it was skipped.
    for job in jobs {
        if id(job)? == 0 || super::text(job, "name")?.trim().is_empty() {
            return Err("Invalid job identity in delivery attempt".into());
        }
    }
    let mut last = primary_end;
    let mut additional = Vec::new();
    for (&name, steps) in required {
        let job = match unique_job(jobs, name) {
            Ok(row) => row,
            Err(reason) => {
                return Ok(Observation::Mismatch {
                    job: Some(name.into()),
                    step: None,
                    reason,
                })
            }
        };
        let Some((start, end)) = current_job_span(run, job)? else {
            return Ok(Observation::Mismatch {
                job: Some(name.into()),
                step: None,
                reason: "verification job ran in a prior attempt",
            });
        };
        let mut row = object([
            ("name", name.into()),
            ("job_id", id(job)?.into()),
            ("started_at", job.field("started_at")?.clone()),
            ("completed_at", job.field("completed_at")?.clone()),
        ]);
        if !steps.is_empty() {
            match step_evidence(job, Some(name), steps, start, end)? {
                Observation::Observed(rows) => {
                    if let Value::Object(fields) = &mut row {
                        fields.insert("steps".into(), rows);
                    }
                }
                mismatch => return Ok(mismatch),
            }
        }
        last = last.max(end);
        additional.push(row);
    }
    Ok(Observation::Observed(object([
        ("additional_jobs", Value::Array(additional)),
        ("completed_at", Value::String(last.to_string())),
        ("after_primary_seconds", elapsed(primary_end, last)?),
        ("merge_to_completion_seconds", elapsed(merged, last)?),
    ])))
}

// Measure from the original instants. Adding rounded intervals can lose a second.
pub(super) fn add_clocks(
    fields: &mut BTreeMap<String, Value>,
    end: Timestamp,
    green: Option<Timestamp>,
    clock: Option<&Value>,
) -> Result<()> {
    if let Some(start) = green {
        fields.insert(
            "trusted_green_to_completion_seconds".into(),
            elapsed(start, end)?,
        );
    }
    if let Some(source) = clock {
        fields.insert(
            "earliest_to_completion_seconds".into(),
            elapsed(stamp(source, "earliest_committed_at")?, end)?,
        );
        if let Some(pr) = source.get("pull_request") {
            fields.insert(
                "open_to_completion_seconds".into(),
                elapsed(stamp(pr, "opened_at")?, end)?,
            );
        }
    }
    Ok(())
}
