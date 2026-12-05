//! Paths, logging, subprocesses and the small Python-compatible string
//! helpers the rest of the helper leans on.

use std::ffi::CStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Log to stderr with the helper's prefix. The service only reads stdout.
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("airpodsd: {}", format!($($arg)*))
    };
}
pub(crate) use log;

/// Like Python's `os.environ.get(name) or None`: unset and empty are the same.
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `$XDG_RUNTIME_DIR/noctalia-airpods`, created 0700.
pub fn runtime_dir() -> PathBuf {
    let base = env_nonempty("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/airpodsd-{}", unsafe { libc::getuid() })));
    let path = base.join("noctalia-airpods");
    let _ = DirBuilder::new().recursive(true).mode(0o700).create(&path);
    path
}

/// `$XDG_STATE_HOME/noctalia-airpods` (default `~/.local/state/...`).
pub fn state_dir() -> PathBuf {
    let base = env_nonempty("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| {
        let home = env_nonempty("HOME").unwrap_or_else(|| "/".into());
        PathBuf::from(home).join(".local/state")
    });
    let path = base.join("noctalia-airpods");
    let _ = fs::create_dir_all(&path);
    path
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("control.sock")
}

pub fn owner_path() -> PathBuf {
    runtime_dir().join("control.owner")
}

/// Held while a daemon replaces or removes the control socket, so a takeover
/// and an old daemon's cleanup never interleave. Released on drop.
pub struct SocketLock(#[allow(dead_code)] File);

pub fn socket_lock() -> io::Result<SocketLock> {
    let f = OpenOptions::new().write(true).create(true).truncate(true).open(runtime_dir().join("control.lock"))?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(SocketLock(f))
}

// ── Errors ────────────────────────────────────────────────────────────────────

/// C `strerror` text, which is what Python puts in `OSError.strerror`.
fn c_strerror(errno: i32) -> String {
    unsafe { CStr::from_ptr(libc::strerror(errno)) }.to_string_lossy().into_owned()
}

/// Python's `e.strerror or e`.
pub fn strerror(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(errno) => c_strerror(errno),
        None if e.kind() == io::ErrorKind::TimedOut => "timed out".into(),
        None => e.to_string(),
    }
}

/// Python's `str(OSError)`: `[Errno 107] Transport endpoint is not connected`.
pub fn os_error_text(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(errno) => format!("[Errno {errno}] {}", c_strerror(errno)),
        None => strerror(e),
    }
}

// ── Strings ───────────────────────────────────────────────────────────────────

/// Python's `str.isspace()` per character: Unicode White_Space plus the
/// four ASCII information separators.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// Python's `str.strip()` with no arguments.
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(py_space)
}

// ── Subprocesses ──────────────────────────────────────────────────────────────

pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run a command with captured output, killed after `timeout`. Like
/// `subprocess.run(..., capture_output=True, timeout=...)`.
pub fn run(prog: &str, args: &[&str], timeout: Duration) -> io::Result<Output> {
    let mut child =
        Command::new(prog).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let deadline = Instant::now() + timeout;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (mut out_open, mut err_open) = (true, true);
    let mut buf = [0u8; 8192];
    while out_open || err_open {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        let mut fds = [
            libc::pollfd { fd: if out_open { out.as_raw_fd() } else { -1 }, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: if err_open { err.as_raw_fd() } else { -1 }, events: libc::POLLIN, revents: 0 },
        ];
        let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        if fds[0].revents != 0 {
            match out.read(&mut buf)? {
                0 => out_open = false,
                n => stdout.extend_from_slice(&buf[..n]),
            }
        }
        if fds[1].revents != 0 {
            match err.read(&mut buf)? {
                0 => err_open = false,
                n => stderr.extend_from_slice(&buf[..n]),
            }
        }
    }
    // Both pipes are closed; the process is exiting or has exited.
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(Output {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_matches_python() {
        assert_eq!(py_strip("  Pods \n"), "Pods");
        assert_eq!(py_strip("\x1cA3063\x1f"), "A3063");
        assert_eq!(py_strip("\u{a0}x\u{2003}"), "x");
        assert_eq!(py_strip(""), "");
    }

    #[test]
    fn error_text_matches_python() {
        let e = io::Error::from_raw_os_error(libc::ECONNREFUSED);
        assert_eq!(strerror(&e), "Connection refused");
        assert_eq!(os_error_text(&e), "[Errno 111] Connection refused");
        let t = io::Error::new(io::ErrorKind::TimedOut, "timed out");
        assert_eq!(strerror(&t), "timed out");
    }

    #[test]
    fn run_captures_and_times_out() {
        let out = run("sh", &["-c", "echo hi; echo oops >&2; exit 3"], Duration::from_secs(5)).unwrap();
        assert!(!out.success);
        assert_eq!(out.stdout, "hi\n");
        assert_eq!(out.stderr, "oops\n");
        let start = Instant::now();
        let err = run("sleep", &["5"], Duration::from_millis(200)).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(run("/nonexistent/airpodsd-test", &[], Duration::from_secs(1)).is_err());
    }

    #[test]
    fn run_reads_large_output() {
        let out = run("sh", &["-c", "head -c 300000 /dev/zero | tr '\\0' a"], Duration::from_secs(5)).unwrap();
        assert!(out.success);
        assert_eq!(out.stdout.len(), 300000);
    }
}
