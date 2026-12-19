use signal_hook::{
    consts::{SIGINT, SIGTERM},
    low_level::pipe,
};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::{fs::MetadataExt, net::UnixStream, process::CommandExt};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub fn log(message: &str) {
    let text = CString::new(message.replace('\0', "�")).unwrap();
    unsafe { libc::syslog(libc::LOG_INFO, c"%s".as_ptr(), text.as_ptr()) }
}

pub fn start_log() {
    unsafe { libc::openlog(c"autodnd".as_ptr(), 0, libc::LOG_USER) }
}

pub fn readable(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

pub struct Shutdown(UnixStream);

impl Shutdown {
    pub fn new() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        pipe::register(SIGINT, writer.try_clone()?)?;
        pipe::register(SIGTERM, writer)?;
        Ok(Self(reader))
    }

    pub fn fd(&self) -> libc::pollfd {
        readable(self.0.as_raw_fd())
    }
}

// Slot zero is always the signal pipe. Leave it readable throughout shutdown,
// including when a snapshot read has to unwind through the JSON parser.
pub fn wait(fds: &mut [libc::pollfd], until: Option<Instant>) -> io::Result<()> {
    loop {
        let timeout = until.map_or(-1, |end| {
            let nanos = end.saturating_duration_since(Instant::now()).as_nanos();
            nanos.div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if fds[0].revents != 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "watcher stopping",
            ));
        }
        return Ok(());
    }
}

pub fn singleton(dir: &Path, stop: &Shutdown) -> io::Result<File> {
    let pid_file = dir.join("autodnd.pid");
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("autodnd.lock"))?;
    let inode = lock.metadata()?;
    let mut signaled = None;
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::WouldBlock {
            return Err(err);
        }
        // Only signal a live process that still has this lock file open,
        // ignoring stale PID files and handling concurrent reloads safely.
        let pid = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        if let Some(pid) =
            pid.filter(|&p| p > 1 && p != std::process::id() as i32 && Some(p) != signaled)
        {
            if let Ok(mut fds) = fs::read_dir(format!("/proc/{pid}/fd")) {
                let holds_lock_file = fds.any(|fd| {
                    fd.ok()
                        .and_then(|f| fs::metadata(f.path()).ok())
                        .is_some_and(|m| m.dev() == inode.dev() && m.ino() == inode.ino())
                });
                if holds_lock_file && unsafe { libc::kill(pid, SIGTERM) } == 0 {
                    signaled = Some(pid);
                }
            }
        }
        wait(
            &mut [stop.fd()],
            Some(Instant::now() + Duration::from_millis(50)),
        )?;
    }
    fs::write(pid_file, format!("{}\n", std::process::id()))?;
    Ok(lock)
}

// Spawn children in their own process group and reap the whole group on every
// return path, including shutdown and a failed spawn of the second monitor.
pub struct ManagedChild {
    child: Child,
    exited: bool,
}

impl ManagedChild {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        command.process_group(0).spawn().map(|child| Self {
            child,
            exited: false,
        })
    }

    pub fn wait(&mut self, stop: &Shutdown, deadline: Option<Instant>) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.exited = true;
                return Ok(status);
            }
            if let Some(end) = deadline {
                check_deadline(end)?;
            }
            let next = Instant::now() + Duration::from_millis(10);
            wait(
                &mut [stop.fd()],
                Some(deadline.map_or(next, |end| end.min(next))),
            )?;
        }
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if !self.exited {
            // The child has not been reaped yet, so its PID/PGID cannot be reused.
            if let Ok(pid) = libc::pid_t::try_from(self.child.id()) {
                if pid > 0 {
                    unsafe { libc::kill(-pid, libc::SIGKILL) };
                }
            }
            let _ = self.child.wait();
        }
    }
}

pub struct PipeChild {
    pub process: ManagedChild,
    pub stdout: ChildStdout,
}

impl PipeChild {
    pub fn start(program: &str, args: &[&str]) -> io::Result<Self> {
        let mut child = ManagedChild::spawn(
            Command::new(program)
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )?;
        let stdout = child.child.stdout.take().expect("piped stdout");
        Ok(Self {
            process: child,
            stdout,
        })
    }
}

fn check_deadline(end: Instant) -> io::Result<()> {
    if Instant::now() >= end {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(())
    }
}

pub struct TimedOutput<'a> {
    pub output: &'a mut ChildStdout,
    pub stop: &'a Shutdown,
    pub end: Instant,
}

impl Read for TimedOutput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_deadline(self.end)?;
        let mut fds = [self.stop.fd(), readable(self.output.as_raw_fd())];
        wait(&mut fds, Some(self.end))?;
        check_deadline(self.end)?;
        self.output.read(buf)
    }
}
