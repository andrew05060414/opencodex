//! Safe CLI child-process launcher, bounded stderr drain, and process-tree kill on cancel/drop.
//!
//! All `std::process::Command::new` invocations inside `acp_adapters` are confined to this module.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::stderr_cap::{DEFAULT_STDERR_RING_CAP_BYTES, StderrRingBuffer};

#[derive(Debug, Clone)]
pub struct ChildSpawnSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub stderr_cap_bytes: usize,
    pub kill_grace: Duration,
}

impl ChildSpawnSpec {
    pub fn new(
        program: impl Into<PathBuf>,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            env,
            stderr_cap_bytes: DEFAULT_STDERR_RING_CAP_BYTES,
            kill_grace: Duration::from_millis(250),
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_stderr_cap(mut self, cap_bytes: usize) -> Self {
        self.stderr_cap_bytes = cap_bytes;
        self
    }
}

const STDERR_JOIN_WAIT_TIMEOUT: Duration = Duration::from_millis(500);
const STDERR_JOIN_KILL_TIMEOUT: Duration = Duration::from_millis(200);

/// Owned child process handle that drains stderr into a bounded ring buffer and terminates
/// its entire process group on explicit `cancel()` or `Drop`.
pub struct ManagedChild {
    child: Child,
    pid: u32,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    stderr_ring: Arc<Mutex<StderrRingBuffer>>,
    stderr_done: Arc<(Mutex<bool>, Condvar)>,
    stderr_thread: Option<JoinHandle<()>>,
    kill_grace: Duration,
    reaped: bool,
}

impl ManagedChild {
    #[expect(
        clippy::disallowed_methods,
        reason = "child_process.rs is the designated CLI child launcher for acp_adapters"
    )]
    pub fn spawn(spec: &ChildSpawnSpec) -> io::Result<Self> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .env_clear()
            .envs(&spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn()?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(BufReader::new);
        let stderr = child.stderr.take();
        let stderr_ring = Arc::new(Mutex::new(StderrRingBuffer::new(spec.stderr_cap_bytes)));
        let stderr_done = Arc::new((Mutex::new(stderr.is_none()), Condvar::new()));
        let stderr_thread = stderr.map(|mut pipe| {
            let ring = Arc::clone(&stderr_ring);
            let done = Arc::clone(&stderr_done);
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = ring.lock() {
                                guard.push(&buf[..n]);
                            }
                        }
                    }
                }
                if let Ok(mut finished) = done.0.lock() {
                    *finished = true;
                    done.1.notify_all();
                }
            })
        });

        Ok(Self {
            child,
            pid,
            stdin,
            stdout,
            stderr_ring,
            stderr_done,
            stderr_thread,
            kill_grace: spec.kill_grace,
            reaped: false,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn write_line(&mut self, line: &str) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "child stdin is closed"))?;
        stdin.write_all(line.as_bytes())?;
        if !line.ends_with('\n') {
            stdin.write_all(b"\n")?;
        }
        stdin.flush()
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "child stdin is closed"))?;
        stdin.write_all(bytes)?;
        stdin.flush()
    }

    pub fn close_stdin(&mut self) {
        self.stdin.take();
    }

    pub fn read_line_bounded(&mut self, max_bytes: usize) -> io::Result<Option<String>> {
        let stdout = self
            .stdout
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "child stdout is closed"))?;
        let mut raw = Vec::new();
        loop {
            let chunk = stdout.fill_buf()?;
            if chunk.is_empty() {
                if raw.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if raw.len().saturating_add(take) > max_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "child stdout line exceeded maximum frame bytes",
                    ));
                }
                raw.extend_from_slice(&chunk[..pos]);
                stdout.consume(take);
                break;
            }
            let take = chunk.len();
            if raw.len().saturating_add(take) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "child stdout line exceeded maximum frame bytes",
                ));
            }
            raw.extend_from_slice(chunk);
            stdout.consume(take);
        }
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        String::from_utf8(raw)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    pub fn read_stdout_chunk(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let stdout = self
            .stdout
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "child stdout is closed"))?;
        stdout.read(buf)
    }

    pub fn stderr_snapshot(&self) -> StderrRingBuffer {
        self.stderr_ring
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| StderrRingBuffer::new(DEFAULT_STDERR_RING_CAP_BYTES))
    }

    pub fn is_alive(&mut self) -> bool {
        if self.reaped {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            linux_pid_is_live(self.pid)
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            bsd_pid_is_live(self.pid)
        }
        #[cfg(not(unix))]
        {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    self.reaped = true;
                    false
                }
                Ok(None) => true,
                Err(_) => false,
            }
        }
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait()?;
        self.reaped = true;
        self.join_stderr_bounded(STDERR_JOIN_WAIT_TIMEOUT);
        Ok(status)
    }

    pub fn kill_tree(&mut self) {
        self.stdin.take();
        self.stdout.take();
        if !self.reaped {
            signal_process_tree(self.pid, self.kill_grace, &mut self.child);
            let _ = self.child.wait();
            self.reaped = true;
        }
        self.join_stderr_bounded(STDERR_JOIN_KILL_TIMEOUT);
    }

    fn join_stderr_bounded(&mut self, timeout: Duration) {
        let Some(handle) = self.stderr_thread.take() else {
            return;
        };
        let completed = match self.stderr_done.0.lock() {
            Ok(guard) => {
                let (guard, _) = self
                    .stderr_done
                    .1
                    .wait_timeout_while(guard, timeout, |done| !*done)
                    .unwrap_or_else(|err| err.into_inner());
                *guard
            }
            Err(_) => false,
        };
        if completed {
            let _ = handle.join();
        }
        // If a detached descendant kept stderr open past timeout, drop the handle without blocking.
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.kill_tree();
    }
}

impl std::fmt::Debug for ManagedChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedChild")
            .field("pid", &self.pid)
            .field("reaped", &self.reaped)
            .finish()
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnixSignal {
    Term,
    Kill,
}

#[cfg(unix)]
impl UnixSignal {
    const fn as_name(self) -> &'static str {
        match self {
            Self::Term => "TERM",
            Self::Kill => "KILL",
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_pid_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.split_whitespace().next()?.chars().next()
}

#[cfg(target_os = "linux")]
fn linux_pid_is_zombie(pid: u32) -> bool {
    matches!(linux_pid_state(pid), Some('Z' | 'X' | 'x'))
}

#[cfg(target_os = "linux")]
fn linux_pid_is_live(pid: u32) -> bool {
    matches!(linux_pid_state(pid), Some(state) if !matches!(state, 'Z' | 'X' | 'x'))
}

#[cfg(all(unix, not(target_os = "linux")))]
#[expect(
    clippy::disallowed_methods,
    reason = "POSIX ps checks child liveness without reaping the leader before PGID kill"
)]
fn bsd_pid_is_live(pid: u32) -> bool {
    let pid_arg = pid.to_string();
    for bin in ["/bin/ps", "/usr/bin/ps"] {
        if let Ok(out) = Command::new(bin)
            .args(["-o", "stat=", "-p", &pid_arg])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            if !out.status.success() {
                return false;
            }
            let state = std::str::from_utf8(&out.stdout).unwrap_or("").trim();
            return !state.is_empty() && !state.starts_with('Z');
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn current_process_pgid() -> Option<u32> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(2)?.parse::<u32>().ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
#[expect(
    clippy::disallowed_methods,
    reason = "POSIX ps utility resolves current PGID without unsafe FFI on BSD/macOS"
)]
fn current_process_pgid() -> Option<u32> {
    let pid = std::process::id().to_string();
    for bin in ["/bin/ps", "/usr/bin/ps"] {
        if let Ok(out) = Command::new(bin)
            .args(["-o", "pgid=", "-p", &pid])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            && out.status.success()
            && let Ok(text) = std::str::from_utf8(&out.stdout)
            && let Ok(pgid) = text.trim().parse::<u32>()
        {
            return Some(pgid);
        }
    }
    None
}

#[cfg(unix)]
fn is_safe_target_pgid(pgid: u32) -> bool {
    if pgid <= 1 || pgid > i32::MAX as u32 || pgid == std::process::id() {
        return false;
    }
    let Some(self_pgid) = current_process_pgid() else {
        return false;
    };
    pgid != self_pgid
}

#[cfg(unix)]
fn unix_kill_args(signal: UnixSignal, pgid: u32) -> Option<[String; 4]> {
    if !is_safe_target_pgid(pgid) {
        return None;
    }
    // Always pass `--` before `-<pgid>` so procps-ng kill does not parse `-1xxxxx` as `-1`.
    Some([
        "-s".to_owned(),
        signal.as_name().to_owned(),
        "--".to_owned(),
        format!("-{pgid}"),
    ])
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "POSIX kill utility signals the isolated process group without unsafe FFI"
)]
fn run_unix_kill(signal: UnixSignal, pgid: u32) {
    let Some(args) = unix_kill_args(signal, pgid) else {
        return;
    };
    for bin in ["/bin/kill", "/usr/bin/kill"] {
        if let Ok(mut proc) = Command::new(bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let _ = proc.wait();
            return;
        }
    }
}

#[cfg(unix)]
fn signal_process_tree(pid: u32, grace: Duration, child: &mut Child) {
    if !is_safe_target_pgid(pid) {
        let _ = child.kill();
        return;
    }
    // Keep the direct child unreaped until after SIGKILL so the kernel cannot recycle its PGID.
    run_unix_kill(UnixSignal::Term, pid);
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        #[cfg(target_os = "linux")]
        if linux_pid_is_zombie(pid) {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    run_unix_kill(UnixSignal::Kill, pid);
    let _ = child.kill();
}

#[cfg(any(windows, test))]
fn is_safe_windows_target_pid(pid: u32) -> bool {
    pid > 4 && pid <= i32::MAX as u32 && pid != std::process::id()
}

#[cfg(any(windows, test))]
fn resolve_windows_taskkill_path(system_root: Option<&str>) -> PathBuf {
    let root = system_root
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(r"C:\Windows");
    PathBuf::from(root).join("System32").join("taskkill.exe")
}

#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "Windows taskkill terminates the child process tree without unsafe FFI"
)]
fn signal_process_tree(pid: u32, _grace: Duration, child: &mut Child) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if !is_safe_windows_target_pid(pid) {
        let _ = child.kill();
        return;
    }
    let system_root = std::env::var("SystemRoot").ok();
    let taskkill = resolve_windows_taskkill_path(system_root.as_deref());
    let pid_arg = pid.to_string();
    if let Ok(mut proc) = Command::new(taskkill)
        .args(["/PID", &pid_arg, "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        let _ = proc.wait();
    }
    let _ = child.kill();
}

#[cfg(all(test, unix))]
mod unix_kill_guard_tests {
    use super::*;

    #[test]
    fn unix_kill_args_uses_end_of_options_and_rejects_unsafe_pgids() {
        assert!(unix_kill_args(UnixSignal::Term, 0).is_none());
        assert!(unix_kill_args(UnixSignal::Term, 1).is_none());
        assert!(unix_kill_args(UnixSignal::Term, std::process::id()).is_none());
        assert!(unix_kill_args(UnixSignal::Kill, u32::MAX).is_none());
        if let Some(pgid) = current_process_pgid() {
            assert!(unix_kill_args(UnixSignal::Term, pgid).is_none());
        }

        let safe_pgid = 1_999_999;
        assert_eq!(
            unix_kill_args(UnixSignal::Term, safe_pgid),
            Some([
                "-s".to_owned(),
                "TERM".to_owned(),
                "--".to_owned(),
                format!("-{safe_pgid}"),
            ])
        );
        assert_eq!(
            unix_kill_args(UnixSignal::Kill, safe_pgid),
            Some([
                "-s".to_owned(),
                "KILL".to_owned(),
                "--".to_owned(),
                format!("-{safe_pgid}"),
            ])
        );

        assert!(!is_safe_windows_target_pid(0));
        assert!(!is_safe_windows_target_pid(4));
        assert!(!is_safe_windows_target_pid(std::process::id()));
        assert!(!is_safe_windows_target_pid(u32::MAX));
        assert!(is_safe_windows_target_pid(12345));
        assert_eq!(
            resolve_windows_taskkill_path(Some(r"D:\Win")),
            PathBuf::from(r"D:\Win")
                .join("System32")
                .join("taskkill.exe")
        );
    }
}
