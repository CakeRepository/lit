//! Rank the seconds a unit store recorded: its slowest units and the floor no sharding beats.
use crate::args::Args;
use crate::files;
use crate::json::{self, object, Value};
use crate::store::job_dir;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

type Result<T> = std::result::Result<T, String>;
const HELP: &str = include_str!("help/slowest-units.txt");
const NAME: &str = "slowest-units";

// Python 3.12 sums floats with compensated summation; the reference command prints that total.
fn total<'a>(values: impl Iterator<Item = &'a f64>) -> f64 {
    let (mut sum, mut correction) = (0.0f64, 0.0f64);
    for &x in values {
        let next = sum + x;
        correction += if sum.abs() >= x.abs() {
            (sum - next) + x
        } else {
            (x - next) + sum
        };
        sum = next;
    }
    sum + correction
}

fn tenths(x: f64) -> Value {
    Value::Number(format!("{x:.1}"))
}

fn recorded(directory: &Path) -> BTreeMap<String, f64> {
    let mut seconds = BTreeMap::new();
    let Ok(entries) = fs::read_dir(directory.join("units")) else {
        return seconds;
    };
    let mut paths: Vec<_> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    for path in paths {
        // A torn or foreign file is skipped, as the reference does.
        let Some(bundle) = files::read(&path)
            .ok()
            .and_then(|data| String::from_utf8(data).ok())
            .and_then(|text| json::parse(&text).ok())
        else {
            continue;
        };
        if !matches!(bundle.get("kind"), Some(Value::String(k)) if k == "lit-unit-footprints") {
            continue;
        }
        let Some(Value::Object(units)) = bundle.get("units") else {
            continue;
        };
        for (name, unit) in units {
            let value = match unit.get("seconds") {
                Some(Value::Number(n)) => n.parse().unwrap_or(0.0),
                _ => 0.0,
            };
            seconds.insert(name.clone(), value);
        }
    }
    seconds
}

fn summary(directory: &Path, top: usize, shards: u64) -> Result<Value> {
    let seconds = recorded(directory);
    let all = total(seconds.values());
    let mut ranked: Vec<(&String, f64)> = seconds.iter().map(|(n, s)| (n, *s)).collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let largest = ranked.first().map_or(0.0, |r| r.1);
    let spread = [
        (0.0, Some(2u64)),
        (2.0, Some(10)),
        (10.0, Some(60)),
        (60.0, None),
    ]
    .into_iter()
    .map(|(low, limit)| {
        let group: Vec<f64> = seconds
            .values()
            .copied()
            .filter(|&s| low <= s && limit.is_none_or(|l| s < l as f64))
            .collect();
        object([
            ("under", limit.map_or(Value::Null, Into::into)),
            ("units", (group.len() as u64).into()),
            ("seconds", tenths(total(group.iter()))),
        ])
    })
    .collect();
    let slowest = ranked
        .iter()
        .take(top)
        .map(|(name, s)| {
            object([
                ("unit", Value::String((*name).clone())),
                ("seconds", tenths(*s)),
                (
                    "percent",
                    tenths(if all == 0.0 { 0.0 } else { 100.0 * s / all }),
                ),
            ])
        })
        .collect();
    Ok(object([
        (
            "job",
            Value::String(
                directory
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or("Non-Unicode job name")?
                    .to_owned(),
            ),
        ),
        ("units", (seconds.len() as u64).into()),
        ("seconds", tenths(all)),
        ("shards", shards.into()),
        // A shard finishes no sooner than its longest unit, however many shards there are.
        ("floor_seconds", tenths(largest.max(all / shards as f64))),
        ("spread", Value::Array(spread)),
        ("slowest", Value::Array(slowest)),
    ]))
}

fn report(argv: &[String]) -> Result<()> {
    let fail = |e: String| crate::args::error(NAME, HELP, e);
    let args = Args::parse(argv, &["--store", "--job", "--top", "--shards"]).map_err(fail)?;
    let store = Path::new(args.required("--store").map_err(fail)?);
    let job = args.required("--job").map_err(fail)?;
    if !args.positional.is_empty() {
        return Err(fail(format!(
            "unrecognized arguments: {}",
            args.positional.join(" ")
        )));
    }
    let range = || "--top is 0 or more and --shards is 1 or more".to_owned();
    let number = |key: &str, default: u64| -> Result<u64> {
        let Some(text) = args.optional(key) else {
            return Ok(default);
        };
        let n: i64 = text
            .parse()
            .map_err(|_| fail(format!("argument {key}: invalid int value: '{text}'")))?;
        u64::try_from(n).map_err(|_| range())
    };
    let (top, shards) = (number("--top", 20)?, number("--shards", 1)?);
    if shards == 0 {
        return Err(range());
    }
    println!(
        "{}",
        json::pretty(&summary(&job_dir(store, job)?, top as usize, shards)?)
    );
    Ok(())
}

pub fn command(argv: &[String]) -> i32 {
    if argv
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        print!("{HELP}");
        return 0;
    }
    match report(argv) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            2
        }
    }
}
