use crate::card::clean_tail;
use crate::config::{Config, Gate};
use anyhow::{bail, Context, Result};
use globset::{Glob, GlobSetBuilder};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const TAIL_BYTES: u64 = 16 * 1024;

#[derive(Clone, Debug)]
pub struct Failure {
    pub gate: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub tail: String,
    pub log: PathBuf,
    pub targets: Vec<String>,
    /// What the gate listed in $RUNWAY_FAILED: the targets or files that failed.
    pub failed: Vec<String>,
}

pub struct Verdict {
    pub fail: Option<Failure>,
    pub secs: f64,
    pub retries: u32,
}

/// Runs the gates on the tree checked out in `wt`, all at once: the first one that fails
/// stops the others. `files` is what the batch changed: it picks the gates and feeds the
/// impact command. Logs go to `<logs>/<label>-<gate>.log`.
pub fn verify(config: &Config, wt: &Path, files: &[String], logs: &Path, label: &str) -> Result<Verdict> {
    let started = Instant::now();
    let done = |fail, retries| Verdict { fail, secs: started.elapsed().as_secs_f64(), retries };

    let targets = match impact_targets(config, wt, files, logs, label)? {
        Ok(targets) => targets,
        Err(fail) => return Ok(done(Some(fail), 0)),
    };
    let mut gates = vec![];
    for gate in &config.gates {
        if applies(gate, files, config.impact.is_some(), &targets)? {
            gates.push(gate);
        }
    }
    let stop = AtomicBool::new(false);
    let runs: Vec<Result<(Option<Failure>, u32)>> = std::thread::scope(|scope| {
        let (targets, stop) = (&targets, &stop);
        let handles: Vec<_> = gates.iter().map(|gate| scope.spawn(move || run_gate(gate, wt, logs, label, targets, stop))).collect();
        handles.into_iter().map(|handle| handle.join().expect("gate thread panicked")).collect()
    });
    // Two gates can fail before either sees the stop: the card names the first in the config.
    let (mut fail, mut retries) = (None, 0);
    for run in runs {
        let (failed, retried) = run?;
        fail = fail.or(failed);
        retries += retried;
    }
    Ok(done(fail, retries))
}

/// One gate with its retries: its failure, unless another gate's failure stopped it, and the retries.
fn run_gate(gate: &Gate, wt: &Path, logs: &Path, label: &str, targets: &[String], stop: &AtomicBool) -> Result<(Option<Failure>, u32)> {
    let log = logs.join(format!("{label}-{}.log", gate.name));
    let failed = logs.join(format!("{label}-{}.failed", gate.name));
    let run = Run { cmd: &gate.run, wt, stdin: None, stdout: None, log: &log, timeout: gate.timeout, stop: Some(stop) };
    let mut attempt = 0;
    loop {
        if failed.exists() {
            std::fs::remove_file(&failed)?;
        }
        let end = run.wait(&[("RUNWAY_TARGETS", &targets.join(" ")), ("RUNWAY_FAILED", &failed.to_string_lossy())])?;
        if end.ok() || end.stopped {
            return Ok((None, attempt));
        }
        let mut fail = failure(&gate.name, end, &log, targets.to_vec())?;
        if attempt == gate.retries || !transient(gate, &fail) {
            stop.store(true, Ordering::Relaxed);
            if failed.exists() {
                fail.failed = lines(&std::fs::read_to_string(&failed)?);
            }
            return Ok((Some(fail), attempt));
        }
        attempt += 1;
        std::thread::sleep(Duration::from_millis(200 << attempt.min(4)));
    }
}

/// A failure the gate's config calls not the change's fault: a listed exit code or output text.
fn transient(gate: &Gate, fail: &Failure) -> bool {
    let by_code = fail.exit_code.is_some_and(|code| gate.retry_exit.contains(&code));
    !fail.timed_out && (by_code || gate.retry_output.iter().any(|text| fail.tail.contains(text.as_str())))
}

fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::trim).filter(|line| !line.is_empty()).map(String::from).collect()
}

/// What an item is known by when a gate names what failed: its impact targets, or without an
/// impact command its changed files. Err is the impact command's failure.
pub fn names(config: &Config, wt: &Path, files: Vec<String>, logs: &Path, label: &str) -> Result<Result<Vec<String>, Failure>> {
    if config.impact.is_none() {
        return Ok(Ok(files));
    }
    impact_targets(config, wt, &files, logs, label)
}

/// Which gates would run for `files` in `wt`, and the impact targets they would get.
pub fn preview(config: &Config, wt: &Path, files: &[String], logs: &Path) -> Result<Value> {
    std::fs::create_dir_all(logs)?;
    let targets = match impact_targets(config, wt, files, logs, &format!("preview-{}", std::process::id()))? {
        Ok(targets) => targets,
        Err(fail) => bail!("the impact command failed (log: {}): {}", fail.log.display(), fail.tail),
    };
    let mut gates = vec![];
    for gate in &config.gates {
        gates.push(json!({ "gate": gate.name, "runs": applies(gate, files, config.impact.is_some(), &targets)? }));
    }
    Ok(json!({ "files": files, "targets": targets, "gates": gates }))
}

/// What the impact command lists for `files`: no command, no targets. Err is its failure.
fn impact_targets(config: &Config, wt: &Path, files: &[String], logs: &Path, label: &str) -> Result<Result<Vec<String>, Failure>> {
    let Some(impact) = &config.impact else { return Ok(Ok(vec![])) };
    let log = logs.join(format!("{label}-impact.log"));
    let out = logs.join(format!("{label}-impact.out"));
    // Every line ends with a newline: `while read` in sh drops a last line that does not.
    let input: String = files.iter().map(|file| format!("{file}\n")).collect();
    let run = Run { cmd: impact, wt, stdin: Some(&input), stdout: Some(&out), log: &log, timeout: 600, stop: None };
    let end = run.wait(&[])?;
    if !end.ok() {
        return Ok(Err(failure("impact", end, &log, vec![])?));
    }
    Ok(Ok(lines(&std::fs::read_to_string(&out)?)))
}

/// True when the impact target `target` covers `name`. A target that ends with `...` or has
/// a `*` is a pattern, as Bazel's `//...`: it covers everything.
pub fn touches(target: &str, name: &str) -> bool {
    target == name || target.ends_with("...") || target.contains('*')
}

fn applies(gate: &Gate, files: &[String], has_impact: bool, targets: &[String]) -> Result<bool> {
    if has_impact && targets.is_empty() && gate.run.contains("RUNWAY_TARGETS") {
        return Ok(false);
    }
    if gate.paths.is_empty() {
        return Ok(true);
    }
    let mut globs = GlobSetBuilder::new();
    for pattern in &gate.paths {
        globs.add(Glob::new(pattern)?);
    }
    let globs = globs.build()?;
    Ok(files.iter().any(|file| globs.is_match(file)))
}

struct Run<'a> {
    cmd: &'a str,
    wt: &'a Path,
    stdin: Option<&'a str>,
    stdout: Option<&'a Path>,
    log: &'a Path,
    timeout: u64,
    /// Set by a gate that failed: the others have nothing left to prove.
    stop: Option<&'a AtomicBool>,
}

struct End {
    code: Option<i32>,
    timed_out: bool,
    stopped: bool,
}

impl End {
    fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }
}

impl Run<'_> {
    fn wait(&self, envs: &[(&str, &str)]) -> Result<End> {
        let log = File::create(self.log).with_context(|| format!("cannot write {}", self.log.display()))?;
        let stdout = match self.stdout {
            Some(path) => File::create(path)?,
            None => log.try_clone()?,
        };
        let mut child = Command::new("sh")
            .args(["-c", self.cmd])
            .current_dir(self.wt)
            .envs(envs.iter().copied())
            .stdin(if self.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(stdout)
            .stderr(log)
            .process_group(0)
            .spawn()
            .with_context(|| format!("cannot run `{}`", self.cmd))?;
        if let Some(input) = self.stdin {
            // A command that ignores stdin closes the pipe early: not an error.
            let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        }
        let deadline = Instant::now() + Duration::from_secs(self.timeout);
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(End { code: status.code(), timed_out: false, stopped: false });
            }
            let stopped = self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed));
            if stopped || Instant::now() >= deadline {
                // The gate runs in its own process group, so its children die with it. Without the `--` procps 4.0.4
                // (Ubuntu 24.04) reads only the first digit: -19999 is -1, every process of the user.
                Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())]).status()?;
                child.wait()?;
                return Ok(End { code: None, timed_out: !stopped, stopped });
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn failure(gate: &str, end: End, log: &Path, targets: Vec<String>) -> Result<Failure> {
    let mut file = File::open(log)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL_BYTES)))?;
    let mut bytes = vec![];
    file.read_to_end(&mut bytes)?;
    Ok(Failure {
        gate: gate.to_string(),
        exit_code: end.code,
        timed_out: end.timed_out,
        tail: clean_tail(&String::from_utf8_lossy(&bytes)),
        log: log.to_path_buf(),
        targets,
        failed: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("runway-gate-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn gates_run_at_once_and_the_first_failure_stops_the_rest() {
        let dir = scratch("fail");
        let config = parse(
            "[[gate]]\nname='slow'\nrun='sleep 30; touch finished'\n[[gate]]\nname='ok'\nrun='true'\n[[gate]]\nname='bad'\nrun='echo boom >&2; exit 7'",
        )
        .unwrap();
        let started = Instant::now();
        let fail = verify(&config, &dir, &[], &dir, "t").unwrap().fail.unwrap();
        assert_eq!((fail.gate.as_str(), fail.exit_code, fail.tail.as_str()), ("bad", Some(7), "boom"));
        assert!(started.elapsed() < Duration::from_secs(10) && !dir.join("finished").exists());

        let both = parse("[[gate]]\nname='a'\nrun='sleep 1'\n[[gate]]\nname='b'\nrun='sleep 1'").unwrap();
        let verdict = verify(&both, &dir, &[], &dir, "u").unwrap();
        assert!(verdict.fail.is_none() && verdict.secs < 1.8, "{}", verdict.secs);
    }

    #[test]
    fn a_gate_with_paths_runs_only_for_matching_files() {
        let dir = scratch("paths");
        let config = parse("[[gate]]\nname='docs'\nrun='false'\npaths=['docs/**']").unwrap();
        assert!(verify(&config, &dir, &["src/a.rs".into()], &dir, "a").unwrap().fail.is_none());
        assert!(verify(&config, &dir, &["docs/a.md".into()], &dir, "b").unwrap().fail.is_some());
    }

    #[test]
    fn a_transient_failure_is_retried_and_a_real_one_is_not() {
        let dir = scratch("retry");
        let flaky = "test -f seen || { touch seen; echo connection reset; exit 75; }";
        let by_code = parse(&format!("[[gate]]\nname='t'\nrun='{flaky}'\nretries=2\nretry_exit=[75]")).unwrap();
        let verdict = verify(&by_code, &dir, &[], &dir, "a").unwrap();
        assert!(verdict.fail.is_none() && verdict.retries == 1);

        std::fs::remove_file(dir.join("seen")).unwrap();
        let by_text = parse(&format!("[[gate]]\nname='t'\nrun='{flaky}'\nretries=1\nretry_output=['connection reset']")).unwrap();
        assert!(verify(&by_text, &dir, &[], &dir, "b").unwrap().fail.is_none());

        let real = parse("[[gate]]\nname='t'\nrun='echo x >> runs; echo ours >> $RUNWAY_FAILED; exit 1'\nretries=3\nretry_exit=[75]").unwrap();
        let verdict = verify(&real, &dir, &[], &dir, "c").unwrap();
        assert_eq!((verdict.retries, verdict.fail.unwrap().failed), (0, vec!["ours".to_string()]));
        assert_eq!(std::fs::read_to_string(dir.join("runs")).unwrap(), "x\n");

        assert!(parse("[[gate]]\nname='t'\nrun='true'\nretries=1").is_err());
    }

    #[test]
    fn a_hanging_gate_is_killed_with_its_children() {
        let dir = scratch("timeout");
        let config = parse("[[gate]]\nname='hang'\nrun='sleep 30 & sleep 30'\ntimeout=1").unwrap();
        let started = Instant::now();
        let fail = verify(&config, &dir, &[], &dir, "t").unwrap().fail.unwrap();
        assert!(fail.timed_out && started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn impact_targets_reach_the_gate_and_an_empty_list_skips_it() {
        let dir = scratch("impact");
        let prefix_each_line = "while read -r file; do echo //$file; done";
        let config = parse(&format!("impact = '{prefix_each_line}'\n[[gate]]\nname='t'\nrun='test \"$RUNWAY_TARGETS\" = \"//a //b\"'")).unwrap();
        assert!(verify(&config, &dir, &["a".into(), "b".into()], &dir, "x").unwrap().fail.is_none());
        let none = parse("impact = 'true'\n[[gate]]\nname='t'\nrun='echo $RUNWAY_TARGETS; false'").unwrap();
        assert!(verify(&none, &dir, &["a".into()], &dir, "y").unwrap().fail.is_none());
    }
}
