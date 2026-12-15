//! The one way Vigie runs a command: captured, bounded by a timeout, never an error. [`Exec`] is the injected runner;
//! [`RealExec`] spawns, [`FakeExec`] answers from a script for tests.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal};
use vigie_core::Env;

/// The timeout of a call that names none.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a child stopped with SIGTERM gets to clean up before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// How long the pipes get after the SIGKILL: a descendant the kill cannot reach may hold one open for ever.
const DRAIN_GRACE: Duration = Duration::from_millis(200);

/// One command to run.
#[derive(Clone, Debug)]
pub struct Call {
    pub argv: Vec<String>,
    /// Variables added to the runner's environment.
    pub env: BTreeMap<String, String>,
    /// Bytes for the child's stdin; without them stdin is closed.
    pub stdin: Option<Vec<u8>>,
    pub timeout: Duration,
}

impl Call {
    /// `argv` in the runner's environment, no stdin, [`RUN_TIMEOUT`].
    pub fn new<I, S>(argv: I) -> Call
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Call {
            argv: argv.into_iter().map(Into::into).collect(),
            env: BTreeMap::new(),
            stdin: None,
            timeout: RUN_TIMEOUT,
        }
    }

    /// One more variable on top of the environment.
    #[must_use]
    pub fn env_add(mut self, name: &str, value: impl Into<String>) -> Call {
        self.env.insert(name.to_owned(), value.into());
        self
    }

    #[must_use]
    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Call {
        self.stdin = Some(bytes.into());
        self
    }

    #[must_use]
    pub fn timeout(mut self, d: Duration) -> Call {
        self.timeout = d;
        self
    }
}

/// What a run left: its exit code and its output, lossy UTF-8.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Ran {
    pub code: i32,
    pub out: String,
    pub err: String,
    /// True when the timeout stopped the run: its `code` is then whatever the stop left.
    pub timed_out: bool,
}

impl Ran {
    /// Exit 0 with this stdout.
    pub fn ok(out: impl Into<String>) -> Ran {
        Ran {
            out: out.into(),
            ..Ran::default()
        }
    }

    /// This exit code, no output.
    pub fn code(code: i32) -> Ran {
        Ran {
            code,
            ..Ran::default()
        }
    }

    #[must_use]
    pub fn with_err(mut self, err: impl Into<String>) -> Ran {
        self.err = err.into();
        self
    }
}

/// Runs a command, injected so a test never spawns.
pub trait Exec: Send + Sync + std::fmt::Debug {
    fn run(&self, call: &Call) -> Ran;
}

/// Spawns for real. The child's environment is `base` plus the call's additions.
#[derive(Debug, Clone)]
pub struct RealExec {
    base: Env,
}

impl RealExec {
    pub fn new(base: Env) -> RealExec {
        RealExec { base }
    }
}

/// A missing binary is a fact about this host, not a crash: `127` is what callers read.
fn cannot_start(err: impl std::fmt::Display) -> Ran {
    Ran::code(127).with_err(err.to_string())
}

/// The exit code, or `128 + signal` for a child a signal killed.
fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

/// A pipe read whole on its own thread: a descendant the stop cannot reach may hold the pipe open past the run.
struct Capture {
    bytes: Arc<Mutex<Vec<u8>>>,
    reader: JoinHandle<()>,
}

fn capture(pipe: Option<impl Read + Send + 'static>) -> Option<Capture> {
    pipe.map(|mut pipe| {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&bytes);
        let reader = std::thread::spawn(move || {
            let mut chunk = [0_u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => kept
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(chunk.get(..n).unwrap_or_default()),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    // A read error ends the capture: what came before it is the output.
                    Err(_) => break,
                }
            }
        });
        Capture { bytes, reader }
    })
}

fn closed(capture: Option<&Capture>) -> bool {
    capture.is_none_or(|capture| capture.reader.is_finished())
}

fn text(capture: Option<Capture>) -> String {
    capture.map_or_else(String::new, |capture| {
        let bytes =
            std::mem::take(&mut *capture.bytes.lock().unwrap_or_else(PoisonError::into_inner));
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

impl Exec for RealExec {
    fn run(&self, call: &Call) -> Ran {
        let Some((program, args)) = call.argv.split_first() else {
            return cannot_start("an empty command line: nothing to run");
        };
        let mut environ: BTreeMap<String, String> = self
            .base
            .vars()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        environ.extend(call.env.iter().map(|(n, v)| (n.clone(), v.clone())));
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .envs(environ)
            .stdin(if call.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // A group of its own, so a stop reaches the descendants that would hold the pipes open.
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => return cannot_start(format!("{program}: {e}")),
        };
        if let (Some(mut stdin), Some(bytes)) = (child.stdin.take(), call.stdin.clone()) {
            // A child that exits without reading its stdin closes the pipe: not the run's failure.
            drop(std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            }));
        }
        let out = capture(child.stdout.take());
        let err = capture(child.stderr.take());
        let group = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
        let signal = |signal: Signal| {
            if let Some(group) = group {
                // A group already gone answers an error: nothing left to stop.
                let _ = rustix::process::kill_process_group(group, signal);
            }
        };
        let deadline = Instant::now().checked_add(call.timeout);
        let (mut status, mut termed, mut killed) = (None, None::<Instant>, None::<Instant>);
        let mut timed_out = false;
        let mut pause = Duration::from_millis(1);
        loop {
            if status.is_none() {
                status = match child.try_wait() {
                    Ok(status) => status,
                    Err(e) => return cannot_start(e),
                };
            }
            if status.is_some() && closed(out.as_ref()) && closed(err.as_ref()) {
                break;
            }
            let now = Instant::now();
            match (termed, killed) {
                (None, _) if deadline.is_some_and(|at| now >= at) => {
                    timed_out = true;
                    termed = Some(now);
                    signal(Signal::TERM);
                }
                (Some(at), None) if now >= at + KILL_GRACE || status.is_some() => {
                    signal(Signal::KILL);
                    killed = Some(now);
                }
                (_, Some(at)) if now >= at + DRAIN_GRACE => break,
                _ => {}
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(10));
        }
        // Unreaped only past the SIGKILL: the wait is short.
        let status = match status.map_or_else(|| child.wait(), Ok) {
            Ok(status) => status,
            Err(e) => return cannot_start(e),
        };
        Ran {
            code: exit_code(status),
            out: text(out),
            err: text(err),
            timed_out,
        }
    }
}

/// Answers from a script: the first rule whose text is a substring of `argv.join(" ")`, else `otherwise`, else 127.
/// Records every call, so a test can prove what ran and what did not.
#[derive(Debug, Default)]
pub struct FakeExec {
    script: Vec<(String, Ran)>,
    otherwise: Option<Ran>,
    calls: Mutex<Vec<Call>>,
}

impl FakeExec {
    pub fn new() -> FakeExec {
        FakeExec::default()
    }

    /// Answers `ran` to a call whose command line contains `contains`; rules are tried in the order added.
    #[must_use]
    pub fn on(mut self, contains: &str, ran: Ran) -> FakeExec {
        self.script.push((contains.to_owned(), ran));
        self
    }

    /// Answers `ran` to a call no rule matches.
    #[must_use]
    pub fn otherwise(mut self, ran: Ran) -> FakeExec {
        self.otherwise = Some(ran);
        self
    }

    /// Every call, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Exec for FakeExec {
    fn run(&self, call: &Call) -> Ran {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        let line = call.argv.join(" ");
        self.script
            .iter()
            .find(|(contains, _)| line.contains(contains.as_str()))
            .map(|(_, ran)| ran.clone())
            .or_else(|| self.otherwise.clone())
            .unwrap_or_else(|| {
                Ran::code(127).with_err(format!("fake exec: nothing scripted for {line}"))
            })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::{Call, Exec, FakeExec, Ran, RealExec};
    use vigie_core::Env;

    #[test]
    fn an_empty_command_line_is_127_without_spawning_anything() {
        let ran = RealExec::new(Env::empty()).run(&Call::new(Vec::<String>::new()));
        assert_eq!(ran.code, 127);
        assert!(ran.err.contains("nothing to run"), "{}", ran.err);
    }

    #[test]
    fn the_fake_answers_the_first_matching_rule_then_otherwise_and_records_calls() {
        let fake = FakeExec::new()
            .on("echo a", Ran::ok("A"))
            .otherwise(Ran::code(1).with_err("no"));
        assert_eq!(fake.run(&Call::new(["echo", "a"])).out, "A");
        assert_eq!(fake.run(&Call::new(["x"])).code, 1);
        assert_eq!(fake.calls().len(), 2);
        assert_eq!(FakeExec::new().run(&Call::new(["x"])).code, 127);
    }
}
