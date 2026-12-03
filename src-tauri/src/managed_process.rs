//! An inference job owns its process group, including nested native workers.
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

pub fn isolate(command: &mut Command) {
    if std::env::var_os("MURMELA_INFERENCE_GROUP").is_none() {
        command.process_group(0);
    }
    command.env("MURMELA_INFERENCE_GROUP", "1");
}

fn terminate(child: &mut Child, owns_group: bool) {
    unsafe {
        // Only target the group created for this child, never our own group.
        if owns_group {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub struct ManagedChild(pub Child, bool);
impl ManagedChild {
    pub fn new(child: Child) -> Self {
        Self(child, std::env::var_os("MURMELA_INFERENCE_GROUP").is_none())
    }
    pub fn kill(&mut self) -> std::io::Result<()> {
        terminate(&mut self.0, self.1);
        Ok(())
    }
}
impl ManagedChild {
    /// Sends `signal` to the child and, when it runs in its own group, to the
    /// helpers it started (the GPU helper of a file job). `SIGSTOP` pauses
    /// them all at once, freeing the CPU and GPU; `SIGCONT` continues them.
    pub fn signal(&self, signal: libc::c_int) -> bool {
        let pid = self.0.id() as i32;
        let target = if self.1 { -pid } else { pid };
        unsafe { libc::kill(target, signal) == 0 }
    }
}
impl std::ops::Deref for ManagedChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}
impl std::ops::DerefMut for ManagedChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}
impl Drop for ManagedChild {
    fn drop(&mut self) {
        terminate(&mut self.0, self.1);
    }
}

/// Lines a worker printed last, kept in memory only.
const STDERR_TAIL_LINES: usize = 64;
/// Long lines (a prompt, a token dump) are cut to this many characters.
const STDERR_LINE_CHARS: usize = 300;

/// Reads a worker's stderr on its own thread instead of discarding it.
///
/// The last lines stay in memory. When the worker's stderr closes (it exited)
/// and those lines show trouble (an assert, an abort, an error), they are
/// written to Murmela's own stderr with the worker's name, next to the app's
/// other diagnostics. Nothing is written to disk: native libraries may print
/// fragments of what they process. Draining also keeps a chatty worker from
/// blocking on a full pipe.
pub fn drain_stderr(child: &mut Child, worker: &'static str) {
    let Some(stderr) = child.stderr.take() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name(format!("{worker}-stderr"))
        .spawn(move || {
            use std::io::BufRead;
            let mut tail = std::collections::VecDeque::with_capacity(STDERR_TAIL_LINES);
            for line in std::io::BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if tail.len() == STDERR_TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line.chars().take(STDERR_LINE_CHARS).collect::<String>());
            }
            if tail.iter().any(|line| shows_trouble(line)) {
                eprintln!("[{worker}] exited; its last {} lines:", tail.len());
                for line in &tail {
                    eprintln!("[{worker}]   {line}");
                }
                remember_failure(worker, tail.into_iter().collect());
            }
        });
}

/// A worker that exited with trouble in its last lines, kept in memory for
/// the diagnostics the user may attach to feedback. Never written to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerFailure {
    pub worker: &'static str,
    /// Local time, "2026-12-02 14:03".
    pub at: String,
    pub lines: Vec<String>,
}

/// The last few failures since Murmela started.
const KEPT_FAILURES: usize = 3;
static FAILURES: std::sync::Mutex<std::collections::VecDeque<WorkerFailure>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

fn remember_failure(worker: &'static str, lines: Vec<String>) {
    if let Ok(mut failures) = FAILURES.lock() {
        if failures.len() == KEPT_FAILURES {
            failures.pop_front();
        }
        failures.push_back(WorkerFailure {
            worker,
            at: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
            lines,
        });
    }
}

/// The workers that failed since Murmela started, oldest first.
pub fn recent_failures() -> Vec<WorkerFailure> {
    FAILURES.lock().map(|failures| failures.iter().cloned().collect()).unwrap_or_default()
}

fn shows_trouble(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["error", "assert", "abort", "fatal", "panicked", "exception", "segmentation", "failed"]
        .iter()
        .any(|word| lower.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(pid: u32) -> String {
        let out = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_child_and_its_group_can_be_paused_and_continued() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30 & wait"]);
        isolate(&mut command);
        let mut child = ManagedChild::new(command.spawn().unwrap());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(child.signal(libc::SIGSTOP));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(state(child.id()).starts_with('T'), "stopped: {}", state(child.id()));
        assert!(child.signal(libc::SIGCONT));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!state(child.id()).starts_with('T'), "running: {}", state(child.id()));
        child.kill().unwrap();
    }

    #[test]
    fn recognises_lines_that_explain_a_crash() {
        assert!(shows_trouble("GGML_ASSERT(ctx->mem_buffer != NULL) failed"));
        assert!(shows_trouble("ggml_metal_init: error: failed to allocate buffer"));
        assert!(shows_trouble("thread 'main' panicked at src/main.rs:1"));
        assert!(!shows_trouble("whisper_init_state: compute buffer (decode) = 100.04 MB"));
        assert!(!shows_trouble("loaded model in 412 ms"));
    }

    #[test]
    fn a_worker_s_stderr_is_drained_until_it_exits() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "for i in 1 2 3; do echo line $i >&2; done"])
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        drain_stderr(&mut child, "test-worker");
        assert!(child.stderr.is_none(), "the pipe moved to the drain thread");
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn a_failing_worker_s_last_lines_are_kept_for_diagnostics() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "echo loading >&2; echo 'GGML_ASSERT(buffer) failed' >&2"])
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        drain_stderr(&mut child, "failing-test-worker");
        child.wait().unwrap();
        let started = std::time::Instant::now();
        let kept = loop {
            let found = recent_failures().into_iter().find(|failure| failure.worker == "failing-test-worker");
            if found.is_some() || started.elapsed() > std::time::Duration::from_secs(2) {
                break found;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let kept = kept.expect("kept");
        assert_eq!(kept.lines, ["loading", "GGML_ASSERT(buffer) failed"]);
        assert!(recent_failures().len() <= KEPT_FAILURES);
    }
}
