//! Partition the wall clock using only the job listing for the observed attempt.
use super::{
    check_job_identity, current_job_span, elapsed, object, stamp, text, Result, Timestamp, Value,
};
use std::collections::BTreeMap;

pub(super) fn measure(run: &Value, jobs: &[Value], delivery: Timestamp) -> Result<Value> {
    let mut spans = Vec::new();
    for job in jobs {
        let conclusion = text(job, "conclusion")?;
        if text(job, "status")? != "completed" || conclusion.is_empty() {
            return Err("Incomplete delivery timeline".into());
        }
        if conclusion == "skipped" {
            // GitHub can give a skipped job an end before its start. It never ran.
            check_job_identity(run, job)?;
        } else if let Some(span) = current_job_span(run, job)? {
            spans.push(span);
        }
    }
    partition(stamp(run, "created_at")?, delivery, spans)
}

fn partition(
    created: Timestamp,
    delivery: Timestamp,
    spans: Vec<(Timestamp, Timestamp)>,
) -> Result<Value> {
    // Half-open spans. Combine coincident endpoints before counting the next
    // interval, so neither job order nor ties can create gaps or overlap.
    let mut events = BTreeMap::from([(delivery, 0i32)]);
    for (start, end) in spans {
        let end = end.min(delivery);
        if start < end {
            *events.entry(start).or_default() += 1;
            *events.entry(end).or_default() -= 1;
        }
    }
    // Run creation can precede earlier attempts. Keep this prefix separate
    // from gaps between observed jobs, even when the entire window is empty.
    let first = events.keys().next().copied().unwrap_or(delivery);
    let mut previous = first;
    let mut active = 0i32;
    let mut totals = [0i128; 3];
    let mut longest = 0;
    let mut gap_start = Value::Null;
    for (time, change) in events {
        let duration = time.as_nanosecond() - previous.as_nanosecond();
        totals[active.min(2) as usize] += duration;
        if active == 0 && duration > longest {
            longest = duration;
            gap_start = Value::String(previous.to_string());
        }
        previous = time;
        active += change;
    }
    let seconds = |ns: i128| Value::from((ns / 1_000_000_000) as u64);
    Ok(object([
        ("before_first_job_seconds", elapsed(created, first)?),
        ("gap_seconds", seconds(totals[0])),
        ("single_job_seconds", seconds(totals[1])),
        ("parallel_seconds", seconds(totals[2])),
        ("longest_gap_seconds", seconds(longest)),
        ("longest_gap_started_at", gap_start),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_every_three_span_schedule_with_a_discrete_clock() {
        // Delivery starts at 4. Include empty jobs, all ties and nesting,
        // jobs crossing delivery and jobs after delivery, in every order.
        let choices: Vec<_> = (0..=6).flat_map(|a| (a..=6).map(move |b| (a, b))).collect();
        let t = |s| Timestamp::from_second(s).unwrap();
        for &a in &choices {
            for &b in &choices {
                for &c in &choices {
                    let spans = [a, b, c];
                    let count = |s| spans.iter().filter(|&&(x, y)| x <= s && s < y).count();
                    let clock: Vec<_> = (0..4).map(count).collect();
                    let prefix = clock.iter().take_while(|&&n| n == 0).count();
                    let rest = &clock[prefix..];
                    let longest = rest.split(|&n| n != 0).map(<[_]>::len).max().unwrap_or(0);
                    let input = spans.iter().map(|&(x, y)| (t(x), t(y))).collect();
                    let row = partition(t(0), t(4), input).unwrap();
                    for (key, expected) in [
                        ("before_first_job_seconds", prefix),
                        ("gap_seconds", rest.iter().filter(|&&n| n == 0).count()),
                        (
                            "single_job_seconds",
                            rest.iter().filter(|&&n| n == 1).count(),
                        ),
                        ("parallel_seconds", rest.iter().filter(|&&n| n > 1).count()),
                        ("longest_gap_seconds", longest),
                    ] {
                        assert_eq!(
                            row.field(key).unwrap(),
                            &Value::from(expected as u64),
                            "{key} {spans:?}"
                        );
                    }
                }
            }
        }
    }
}
