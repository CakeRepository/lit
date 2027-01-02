use super::*;
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::mpsc,
    time::Instant,
};

pub(super) const CALLS: &str = "open,openat,openat2,creat,stat,lstat,newfstatat,statx,access,faccessat,faccessat2,readlink,readlinkat";
pub(super) fn seconds(start: Instant) -> Value {
    Value::Number(format!("{:.1}", start.elapsed().as_secs_f64()))
}
pub(super) struct Runner<'a> {
    pub template: &'a [String],
    pub root: &'a Path,
    pub inputs: inputs::Inputs<'a>,
}
pub(super) struct Class {
    pub name: String,
    pub files: Map,
    pub status: i32,
    pub elapsed: Value,
    log: Vec<u8>,
}
impl Runner<'_> {
    pub fn run(
        &self,
        names: &[String],
        all: bool,
        log: Option<&mut fs::File>,
        trace: Option<&Path>,
    ) -> Result<(i32, Value)> {
        let mut argv = Vec::<std::ffi::OsString>::new();
        if let Some(trace) = trace {
            argv.extend(
                ["strace", "-f", "-qq", "-y", "-xx", "--seccomp-bpf", "-e"].map(Into::into),
            );
            argv.extend([format!("trace={CALLS}").into(), "-o".into(), trace.into()]);
        }
        for part in self.template {
            if part == "{filter}" {
                if !all {
                    argv.push("--filter".into());
                    argv.push(
                        names
                            .iter()
                            .map(|n| format!("FullyQualifiedName~{n}."))
                            .collect::<Vec<_>>()
                            .join("|")
                            .into(),
                    );
                }
            } else {
                argv.push(part.into());
            }
        }
        let (program, args) = argv.split_first().ok_or("Missing .NET test command")?;
        let mut cmd = Command::new(program);
        cmd.args(args).current_dir(self.root);
        if let Some(log) = log {
            writeln!(
                log,
                "$ {}",
                argv.iter()
                    .map(|s| format!("{s:?}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
            .map_err(io)?;
            cmd.stdout(Stdio::from(log.try_clone().map_err(io)?))
                .stderr(Stdio::from(log.try_clone().map_err(io)?));
        }
        let start = Instant::now();
        let code = crate::parity::exit_code(&cmd.status().map_err(io)?);
        Ok((code, seconds(start)))
    }
    fn class(&self, name: &str) -> Result<Class> {
        let tmp = crate::run::private_dir("lit-dotnet-class-")
            .tempdir()
            .map_err(io)?;
        let trace = tmp.path().join("strace.log");
        let log_path = tmp.path().join("run.log");
        let mut log = fs::File::create(&log_path).map_err(io)?;
        let (status, elapsed) =
            self.run(&[name.to_owned()], false, Some(&mut log), Some(&trace))?;
        let files = if status == 0 {
            self.inputs.observed(&trace)?
        } else {
            Map::new()
        };
        let log = if status == 0 {
            Vec::new()
        } else {
            let v = fs::read(log_path).map_err(io)?;
            v[v.len().saturating_sub(20000)..].to_vec()
        };
        Ok(Class {
            name: name.into(),
            files,
            status,
            elapsed,
            log,
        })
    }
    pub fn record(
        &self,
        names: &[String],
        jobs: usize,
        log: &mut Option<fs::File>,
        mut done: impl FnMut(Class) -> Result<()>,
    ) -> Result<Value> {
        let start = Instant::now();
        record_classes(
            names,
            jobs,
            |name| self.class(name),
            |c| {
                if let Some(log) = log {
                    writeln!(
                        log,
                        "--- {}: exit {} in {}s, {} data inputs",
                        c.name,
                        c.status,
                        crate::json::canonical(&c.elapsed),
                        c.files.len()
                    )
                    .map_err(io)?;
                    log.write_all(&c.log).map_err(io)?;
                }
                done(c)
            },
        )?;
        Ok(seconds(start))
    }
}

// Each worker gets its next class only after the recorder has accepted
// the previous result. Dropping the replies stops the workers on error.
// A nonzero test exit is still a class result, so it does not stop dispatch.
fn record_classes<T: Send>(
    names: &[String],
    jobs: usize,
    run: impl Fn(&str) -> Result<T> + Sync,
    mut accept: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let mut waiting = names.iter();
        for first in waiting.by_ref().take(jobs.max(1)) {
            let tx = tx.clone();
            let run = &run;
            scope.spawn(move || {
                let mut name = first;
                loop {
                    let (reply, next) = mpsc::channel();
                    if tx.send((run(name), reply)).is_err() {
                        break;
                    }
                    let Ok(more) = next.recv() else {
                        break;
                    };
                    name = more;
                }
            });
        }
        drop(tx);
        for (result, reply) in rx {
            accept(result?)?;
            if let Some(name) = waiting.next() {
                reply.send(name).map_err(io)?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Barrier, Mutex};

    #[test]
    fn recorder_errors_only_drain_the_active_workers() {
        let names: Vec<_> = (0..32).map(|i| format!("Class{i:02}")).collect();
        for jobs in [1, 4] {
            for trace_error in [true, false] {
                let first_wave = Barrier::new(jobs);
                let finished = Mutex::new(Vec::new());
                let result = record_classes(
                    &names,
                    jobs,
                    |name| {
                        if names[..jobs].iter().any(|n| n == name) {
                            first_wave.wait();
                        }
                        finished.lock().unwrap().push(name.to_owned());
                        if trace_error {
                            Err("trace".into())
                        } else {
                            Ok(())
                        }
                    },
                    |_| Err("checkpoint".into()),
                );
                assert_eq!(
                    result.unwrap_err(),
                    if trace_error { "trace" } else { "checkpoint" }
                );
                let mut got = finished.into_inner().unwrap();
                got.sort();
                assert_eq!(got, names[..jobs]);
            }
        }
    }

    #[test]
    fn test_failures_are_results_and_every_class_runs_once() {
        let names = ["D", "C", "A", "B"].map(String::from);
        for jobs in [0, 1, 3, 9] {
            let mut got = Vec::new();
            record_classes(
                &names,
                jobs,
                |name| Ok((name.to_owned(), i32::from(name == "D"))),
                |result| {
                    got.push(result);
                    Ok(())
                },
            )
            .unwrap();
            let mut expected = names.clone().map(|name| {
                let status = i32::from(name == "D");
                (name, status)
            });
            if jobs > 1 {
                expected.sort();
                got.sort();
            }
            assert_eq!(got, expected);
        }
    }
}
