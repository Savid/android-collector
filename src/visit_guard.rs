//! Keep a duplicate of the kernel lease until the private UI daemon has stopped.
//! A Unix socket is the sole link to the visit. Parent exit signals EOF, even on SIGKILL.
use serde_json::Value;
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub(super) struct Guard {
    channel: BufReader<UnixStream>,
    child: Child,
}
impl Guard {
    pub fn start(lock: &File, harness: &Path, session: &Path, policy: &str) -> io::Result<Self> {
        let (local, remote) = UnixStream::pair()?;
        // Inherit the open file description on fd 0 and the private socket on fd 1.
        let child = Command::new(std::env::current_exe()?)
            .arg("__visit_guard")
            .arg(harness)
            .arg(session)
            .arg(policy)
            .stdin(lock.try_clone()?)
            .stdout(OwnedFd::from(remote))
            .spawn()?;
        Ok(Self {
            channel: BufReader::new(local),
            child,
        })
    }
    pub fn request(&mut self, req: &Value) -> io::Result<Value> {
        writeln!(self.channel.get_mut(), "{req}")?;
        let mut reply = String::new();
        self.channel.read_line(&mut reply)?;
        serde_json::from_str(&reply).map_err(io::Error::other)
    }
    pub fn stop(mut self, harness: &Path, session: &Path) -> io::Result<()> {
        drop(self.channel);
        if !self.child.wait().is_ok_and(|s| s.success()) {
            // The guard itself may have died during a request. Its parent
            // still owns the screen and can finish cleanup before unlocking.
            shutdown(harness, session)?;
            return Err(io::Error::other("UI session cleanup failed"));
        }
        Ok(())
    }
}

// The generic CLI allows ten-minute actions. Visits issue individual, short
// gestures and reads. A stuck CLI must not keep the lease forever after EOF.
// Only kill its client here. The separate stop command owns daemon cleanup.
fn bounded(cmd: Command, limit: Duration) -> io::Result<(ExitStatus, Vec<u8>)> {
    run_client(cmd, limit, false)
}

// Unlike the harness client, a shell may leave a pipeline holding the
// inherited screen lock. Reap that group before returning a timeout.
pub(super) fn shell(mut cmd: Command, limit: Duration) -> io::Result<(ExitStatus, Vec<u8>)> {
    cmd.process_group(0);
    run_client(cmd, limit, true)
}

fn run_client(mut cmd: Command, limit: Duration, group: bool) -> io::Result<(ExitStatus, Vec<u8>)> {
    // An orphaned request could start a new daemon after parent cleanup.
    // Linux resets this signal on fork, so the independent daemon remains
    // subject to normal session shutdown. Check for a death before prctl too.
    let parent = std::process::id();
    // SAFETY: only raw system calls and non-allocating error construction
    // are used between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            Ok(())
        });
    }
    let (mut socket, writer) = UnixStream::pair()?;
    let mut child = cmd
        .stdout(OwnedFd::from(writer))
        .stderr(Stdio::null())
        .spawn()?;
    drop(cmd);
    let deadline = Instant::now() + limit;
    let mut out = Vec::new();
    let mut buf = [0; 8192];
    let result = (|| {
        while Instant::now() < deadline {
            socket.set_read_timeout(Some(
                deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
            ))?;
            let len = match socket.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => return Err(e),
            };
            out.extend_from_slice(&buf[..len]);
        }
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "UI client timed out",
                ));
            }
            if let Some(status) = child.try_wait()? {
                return Ok((status, out));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    })();
    if result.is_err() {
        if group {
            // SAFETY: the child owns its process group and has not been
            // reaped, so its PID cannot have been reused.
            unsafe {
                libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
            }
        }
        let _ = child.kill();
        child.wait()?;
    }
    result
}

fn cli(harness: &Path, session: &Path) -> Command {
    let mut cmd = Command::new(harness);
    cmd.arg("--dir")
        .arg(session)
        .arg("--json")
        .stdin(Stdio::null());
    cmd
}

/// A daemon that hangs would hold the screen for good. Its lock proves when it is gone.
const PATIENCE: Duration = Duration::from_secs(60);

fn kill_holder(lock: &File) -> io::Result<()> {
    let meta = lock.metadata()?;
    let (dev, ino) = (meta.dev(), meta.ino());
    let id = format!("{:02x}:{:02x}:{ino}", libc::major(dev), libc::minor(dev));
    // 1: FLOCK  ADVISORY  WRITE 1234 fd:02:5678 0 EOF
    for line in std::fs::read_to_string("/proc/locks")?.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if let [_, "FLOCK", _, "WRITE", pid, file, ..] = fields[..]
            && file == id
            && let Ok(pid @ 2..) = pid.parse::<libc::pid_t>()
            // The process that took the lock may be gone and its number reused.
            && std::fs::read_dir(format!("/proc/{pid}/fd"))?.flatten().any(|fd| {
                std::fs::metadata(fd.path()).is_ok_and(|m| (m.dev(), m.ino()) == (dev, ino))
            })
        {
            // SAFETY: kill has no memory effects. This process has the lock file open.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
    Ok(())
}

fn shutdown(harness: &Path, session: &Path) -> io::Result<()> {
    let stop = || {
        let mut cmd = cli(harness, session);
        cmd.arg("stop");
        bounded(cmd, Duration::from_secs(12)).is_ok_and(|(status, _)| status.success())
    };
    if stop() {
        return Ok(());
    }
    // A failed CLI says nothing about the daemon. It holds sock.lock for
    // its lifetime. A probe error cannot establish that the daemon is gone.
    let lock = session.join("sock.lock");
    let start = Instant::now();
    loop {
        match File::options().write(true).open(&lock) {
            Ok(f) => match f.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if start.elapsed() > PATIENCE => {
                    // On an error keep the screen and try again.
                    let _ = kill_holder(&f);
                }
                Err(_) => (),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(_) => (),
        }
        std::thread::sleep(Duration::from_secs(1));
        if stop() {
            break;
        }
    }
    Err(io::Error::other("private harness did not stop cleanly"))
}

pub fn serve(harness: &Path, session: &Path, policy: &str) -> io::Result<()> {
    let socket = UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut channel = BufReader::new(socket);
    let mut serve = || -> io::Result<()> {
        let mut line = String::new();
        while channel.read_line(&mut line)? != 0 {
            let mut request = cli(harness, session);
            request.args(["--policy", policy, "request", line.trim_end()]);
            let (_, out) = bounded(request, Duration::from_secs(30))?;
            let reply: Value = serde_json::from_slice(&out).map_err(io::Error::other)?;
            writeln!(channel.get_mut(), "{reply}")?;
            line.clear();
        }
        Ok(())
    };
    let result = serve();
    shutdown(harness, session)?;
    match result {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stuck_client_is_reaped_even_if_it_closes_stdout() {
        for script in ["exec sleep 5", "exec 1>&-; exec sleep 5"] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            let start = Instant::now();
            let err = bounded(cmd, Duration::from_millis(80)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[test]
    fn a_stuck_shell_cannot_leave_its_lease_in_a_pipeline() {
        let path = std::env::temp_dir().join(format!("shell-lease-{}", std::process::id()));
        let lock = File::create_new(&path).unwrap();
        lock.try_lock().unwrap();
        let mut cmd = Command::new("sh");
        cmd.stdin(lock)
            .args(["-c", "exec 3<&0; exec </dev/null; sleep 10 | cat"]);
        let err = shell(cmd, Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let next = File::open(&path).unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        while next.try_lock().is_err() {
            assert!(Instant::now() < until, "pipeline retained lease");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_guard_runs_parent_cleanup() {
        let (local, _remote) = UnixStream::pair().unwrap();
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        child.kill().unwrap();
        let guard = Guard {
            channel: BufReader::new(local),
            child,
        };
        let dir = std::env::temp_dir().join(format!("guard-cleanup-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let harness = dir.join("fake");
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &harness,
            "#!/bin/sh\n[ \"$4\" = stop ] && touch \"$2/stopped\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&harness, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(guard.stop(&harness, &dir).is_err());
        assert!(dir.join("stopped").is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_daemon_that_hangs_is_killed_through_its_lock() {
        let path = std::env::temp_dir().join(format!("holder-{}", std::process::id()));
        let lock = File::create(&path).unwrap();
        let mut holder = Command::new("flock")
            .args(["--no-fork".as_ref(), path.as_os_str()])
            .args(["sleep", "60"])
            .spawn()
            .unwrap();
        while lock.try_lock().is_ok() {
            lock.unlock().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        kill_holder(&lock).unwrap();
        assert!(!holder.wait().unwrap().success());
        lock.try_lock().unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
