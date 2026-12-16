//! The same unit name can select different tests with different arguments.
//! Only a directory argument that LIT generated for {lcov} is variable.
use crate::json::Value;

pub(crate) fn expand(template: &[String], name: &str, coverage: bool) -> Vec<Option<String>> {
    let mut args = Vec::new();
    for part in template {
        if part == "{lcov}" {
            if coverage {
                args.extend([
                    Some("--coverage".into()),
                    Some("--coverage-reporter=lcov".into()),
                    None,
                ]);
            }
        } else {
            args.push(Some(part.replace("{}", name)));
        }
    }
    args
}

// Keep argument boundaries and distinguish a generated argument from every
// possible literal. Store positions separately so each still records actual argv.
pub(crate) fn slots(args: &[Option<String>]) -> Vec<Value> {
    args.iter()
        .enumerate()
        .filter(|(_, arg)| arg.is_none())
        .map(|(i, _)| Value::from(i as u64))
        .collect()
}

pub(crate) fn identity(cwd: &str, args: Vec<Option<String>>) -> Value {
    let argv = args
        .into_iter()
        .map(|s| s.map_or(Value::Null, Value::String));
    Value::Array(vec![cwd.into(), Value::Array(argv.collect())])
}

pub(crate) fn recorded(bundle: &Value, name: &str) -> Option<Value> {
    if bundle.get("command") != Some(&Value::Null) {
        return None;
    }
    let cwd = bundle.get("cwd")?.string().ok()?;
    let args = bundle.get("each")?.get(name)?.array().ok()?;
    let mut argv = args
        .iter()
        .map(|arg| arg.string().ok().map(|s| Some(s.to_owned())))
        .collect::<Option<Vec<_>>>()?;
    if argv.is_empty() {
        return None;
    }
    if let Some(positions) = bundle.get("lcov_slots") {
        let mut last = None;
        for slot in positions.array().ok()? {
            let i = usize::try_from(slot.number().ok()?).ok()?;
            if i < 2
                || last.is_some_and(|prev| i <= prev)
                || argv.get(i - 2)?.as_deref() != Some("--coverage")
                || argv.get(i - 1)?.as_deref() != Some("--coverage-reporter=lcov")
                || argv
                    .get(i)?
                    .as_deref()?
                    .strip_prefix("--coverage-dir=")?
                    .is_empty()
            {
                return None;
            }
            argv[i] = None;
            last = Some(i);
        }
    }
    Some(identity(cwd, argv))
}
