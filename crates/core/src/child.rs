//! Child-process runner (plan section 4, rules 1-2): the ONLY way
//! this app spawns processes (`schtasks.exe`, `icacls.exe`, the
//! elevated self re-launch helper is the one ShellExecute exception
//! in the win crate).
//!
//! Non-negotiable rules, designed against the Python updater's
//! `pause` hang (plan section 0): stdin is **closed**
//! (`Stdio::null()`), stdout/stderr are captured, there is a **hard
//! timeout** after which the child is killed, and the exit code is
//! always checked and logged. A child that waits for a keypress
//! gets EOF instead of hanging forever; a child that sleeps forever
//! is killed at the timeout. Both cases are regression-tested.

use crate::log::Logger;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Default timeout for `schtasks.exe` / `icacls.exe` calls.
pub const DEFAULT_CHILD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpec {
    pub program: String,
    pub args: Vec<String>,
    pub timeout: Duration,
    pub cwd: Option<PathBuf>,
}

impl ChildSpec {
    pub fn new(program: impl Into<String>, args: Vec<String>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            args,
            timeout,
            cwd: None,
        }
    }

    /// Human-readable command line for logs (args with spaces are
    /// quoted; this is display only, never re-parsed).
    pub fn display(&self) -> String {
        let mut parts = vec![quote_for_display(&self.program)];
        parts.extend(self.args.iter().map(|a| quote_for_display(a)));
        parts.join(" ")
    }
}

fn quote_for_display(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildStatus {
    /// Process exited; `None` = terminated by signal (Unix).
    Exited(Option<i32>),
    /// Killed after the hard timeout.
    TimedOut,
    /// Could not even spawn (missing exe, permissions, ...).
    SpawnFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildOutcome {
    pub status: ChildStatus,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
}

impl ChildOutcome {
    pub fn success(&self) -> bool {
        self.status == ChildStatus::Exited(Some(0))
    }

    /// Combined output, trimmed, for error details / classification.
    pub fn output_text(&self) -> String {
        let mut text = self.stdout.trim().to_string();
        let err = self.stderr.trim();
        if !err.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(err);
        }
        text
    }

    pub fn describe(&self) -> String {
        match &self.status {
            ChildStatus::Exited(Some(code)) => format!("exit code {code}"),
            ChildStatus::Exited(None) => "terminated by signal".to_string(),
            ChildStatus::TimedOut => {
                format!("timed out after {:?} and was killed", self.elapsed)
            }
            ChildStatus::SpawnFailed(e) => format!("could not start: {e}"),
        }
    }
}

/// Injectable runner so registration logic is testable with a fake
/// (rust-testing: mock the OS boundary, keep logic real).
pub trait CommandRunner {
    fn run(&self, spec: &ChildSpec) -> ChildOutcome;
}

/// Production runner: real `std::process` with the section-4 rules.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealRunner;

impl CommandRunner for RealRunner {
    fn run(&self, spec: &ChildSpec) -> ChildOutcome {
        run_child(spec)
    }
}

impl<F: Fn(&ChildSpec) -> ChildOutcome> CommandRunner for F {
    fn run(&self, spec: &ChildSpec) -> ChildOutcome {
        self(spec)
    }
}

/// Run one child to completion or timeout. Never panics, never
/// blocks past `spec.timeout` (plus a small kill/reap grace).
pub fn run_child(spec: &ChildSpec) -> ChildOutcome {
    let started = Instant::now();
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(Stdio::null()) // closed: a `pause`-style child gets EOF
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    #[cfg(windows)]
    {
        // GUI-subsystem parent: never flash a console window for
        // schtasks/icacls (Python CREATE_NO_WINDOW parity).
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child: Child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            return ChildOutcome {
                status: ChildStatus::SpawnFailed(e.to_string()),
                stdout: String::new(),
                stderr: String::new(),
                elapsed: started.elapsed(),
            };
        }
    };

    // Drain both pipes on threads so a chatty child cannot deadlock
    // on a full pipe buffer while we poll for exit. Results come
    // back over channels so collection can be time-bounded below:
    // a killed child's *grandchild* (e.g. an installer helper) can
    // inherit the pipe and hold it open long after the kill, and
    // joining the drain threads would re-create the hang the
    // timeout exists to prevent (Step 9 regression).
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel::<String>();
    if let Some(mut pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = stdout_tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
    }
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel::<String>();
    if let Some(mut pipe) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = stderr_tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
    }

    let deadline = started + spec.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(exit)) => break ChildStatus::Exited(exit.code()),
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Hard timeout: kill, then reap so no zombie /
                    // locked file is left behind.
                    let _ = child.kill();
                    let _ = child.wait();
                    break ChildStatus::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => break ChildStatus::SpawnFailed(format!("wait failed: {e}")),
        }
    };

    // Bounded collection: normal exit EOFs both pipes at once; a
    // grandchild holding a pipe open gets a short grace, then the
    // drain thread is abandoned (detached) instead of hanging us.
    let grace = Duration::from_millis(500);
    let stdout = stdout_rx.recv_timeout(grace).unwrap_or_default();
    let stderr = stderr_rx.recv_timeout(grace).unwrap_or_default();
    ChildOutcome {
        status,
        stdout,
        stderr,
        elapsed: started.elapsed(),
    }
}

/// Run + log (plan section 4 rule 5): command, result, and captured
/// output all land in `data/wallpaper.log`, so a failed registration
/// on the user's PC is diagnosable from the log alone.
pub fn run_logged(
    runner: &dyn CommandRunner,
    spec: &ChildSpec,
    log: &Logger,
    label: &str,
) -> ChildOutcome {
    log.info(&format!("{label}: running {}", spec.display()));
    let outcome = runner.run(spec);
    if outcome.success() {
        log.info(&format!(
            "{label}: {} ({})",
            spec.program,
            outcome.describe()
        ));
    } else {
        log.error(&format!(
            "{label}: {} {}",
            spec.display(),
            outcome.describe()
        ));
    }
    let output = outcome.output_text();
    if !output.is_empty() {
        // Cap: schtasks/icacls output is a few lines; never let a
        // runaway child flood the rotating log.
        let capped: String = output.chars().take(2000).collect();
        log.info(&format!("{label}: output: {capped}"));
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(program: &str, args: &[&str], timeout_ms: u64) -> ChildSpec {
        ChildSpec::new(
            program,
            args.iter().map(|a| a.to_string()).collect(),
            Duration::from_millis(timeout_ms),
        )
    }

    #[cfg(unix)]
    #[test]
    fn captures_output_and_exit_code() {
        let outcome = run_child(&spec("sh", &["-c", "echo out; echo err >&2; exit 3"], 5000));
        assert_eq!(outcome.status, ChildStatus::Exited(Some(3)));
        assert!(!outcome.success());
        assert_eq!(outcome.stdout.trim(), "out");
        assert_eq!(outcome.stderr.trim(), "err");
    }

    #[cfg(windows)]
    #[test]
    fn captures_output_and_exit_code() {
        let outcome = run_child(&spec(
            "cmd",
            &["/C", "echo out & echo err 1>&2 & exit 3"],
            5000,
        ));
        assert_eq!(outcome.status, ChildStatus::Exited(Some(3)));
        assert!(outcome.stdout.contains("out"));
        assert!(outcome.stderr.contains("err"));
    }

    /// Regression test for the Python updater `pause` hang (plan
    /// section 0/4): a child waiting on stdin must get EOF from the
    /// closed stdin and finish, never block the caller.
    #[cfg(unix)]
    #[test]
    fn child_waiting_on_stdin_gets_eof_not_hang() {
        // `cat` with a terminal/pipe stdin would wait forever.
        let outcome = run_child(&spec("cat", &[], 5000));
        assert!(outcome.success(), "{outcome:?}");
        assert!(outcome.elapsed < Duration::from_secs(4));
    }

    #[cfg(windows)]
    #[test]
    fn child_waiting_on_stdin_gets_eof_not_hang() {
        // `pause` is the exact Python bug; closed stdin ends it.
        let outcome = run_child(&spec("cmd", &["/C", "pause"], 5000));
        assert!(outcome.elapsed < Duration::from_secs(4), "{outcome:?}");
    }

    /// Hang simulation (plan section 4 test matrix): a child that
    /// sleeps far past the timeout is killed at the timeout and the
    /// failure is surfaced, not waited out.
    #[cfg(unix)]
    #[test]
    fn sleeping_child_killed_at_timeout() {
        let outcome = run_child(&spec("sleep", &["30"], 300));
        assert_eq!(outcome.status, ChildStatus::TimedOut);
        assert!(!outcome.success());
        assert!(outcome.elapsed < Duration::from_secs(5), "{outcome:?}");
        assert!(outcome.describe().contains("timed out"));
    }

    #[cfg(windows)]
    #[test]
    fn sleeping_child_killed_at_timeout() {
        let outcome = run_child(&spec("ping", &["-n", "30", "127.0.0.1"], 300));
        assert_eq!(outcome.status, ChildStatus::TimedOut);
        assert!(outcome.elapsed < Duration::from_secs(5), "{outcome:?}");
    }

    #[test]
    fn spawn_failure_is_outcome_not_panic() {
        let outcome = run_child(&spec("no-such-program-xyz-rs", &[], 1000));
        assert!(matches!(outcome.status, ChildStatus::SpawnFailed(_)));
        assert!(!outcome.success());
    }

    #[test]
    fn display_quotes_args_with_spaces() {
        let s = spec("schtasks.exe", &["/Create", "/TN", "My Task"], 1000);
        assert_eq!(s.display(), "schtasks.exe /Create /TN \"My Task\"");
    }

    #[test]
    fn run_logged_writes_command_result_and_output() {
        let tmp = tempfile::tempdir().unwrap();
        let log = Logger::new(tmp.path().join("wallpaper.log"), false, false);
        let fake = |_spec: &ChildSpec| ChildOutcome {
            status: ChildStatus::Exited(Some(1)),
            stdout: "ERROR: access denied".into(),
            stderr: String::new(),
            elapsed: Duration::from_millis(5),
        };
        let outcome = run_logged(
            &fake,
            &spec("schtasks.exe", &["/Delete"], 1000),
            &log,
            "Unregister",
        );
        assert!(!outcome.success());
        let text = std::fs::read_to_string(tmp.path().join("wallpaper.log")).unwrap();
        assert!(text.contains("running schtasks.exe /Delete"), "{text}");
        assert!(text.contains("exit code 1"), "{text}");
        assert!(text.contains("access denied"), "{text}");
    }
}
