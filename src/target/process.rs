use std::collections::{HashSet, VecDeque};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;

pub(crate) const TERM_GRACE: Duration = Duration::from_secs(2);
pub(crate) const OUTPUT_GRACE: Duration = Duration::from_millis(100);
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const OUTPUT_LIMIT: usize = 64 * 1024;

static ACTIVE_GROUPS: LazyLock<Mutex<HashSet<u32>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) fn enable_terminal_cleanup() -> Result<(), String> {
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();
    INSTALLED
        .get_or_init(|| {
            use signal_hook::{consts::SIGINT, iterator::Signals};
            let mut signals = Signals::new([SIGINT]).map_err(|error| error.to_string())?;
            thread::Builder::new()
                .name("nadir-interrupt".into())
                .spawn(move || {
                    if signals.forever().next().is_some() {
                        let active = ACTIVE_GROUPS.lock().unwrap();
                        for &pid in active.iter() {
                            let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
                        }
                        let _ = signal_hook::low_level::emulate_default_handler(SIGINT);
                        std::process::exit(130);
                    }
                })
                .map_err(|error| error.to_string())?;
            Ok(())
        })
        .clone()
}

pub(crate) struct ProcessGroup {
    child: Option<Child>,
    status: Option<ExitStatus>,
}

impl ProcessGroup {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        let mut active = ACTIVE_GROUPS.lock().unwrap();
        let child = command.process_group(0).spawn()?;
        active.insert(child.id());
        Ok(Self {
            child: Some(child),
            status: None,
        })
    }

    pub(crate) fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    pub(crate) fn poll(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = &mut self.child else {
            return Ok(self.status);
        };
        let mut active = ACTIVE_GROUPS.lock().unwrap();
        let Some(status) = poll_child(child)? else {
            return Ok(None);
        };
        active.remove(&child.id());
        self.status = Some(status);
        self.child = None;
        Ok(self.status)
    }

    pub(crate) fn stop(&mut self, grace: Duration) -> io::Result<Option<ExitStatus>> {
        let Some(child) = &self.child else {
            return Ok(self.status);
        };
        if !grace.is_zero() {
            let signaled = signal_group(child, Signal::SIGTERM);
            match self.wait_until(Instant::now() + grace) {
                Ok(Some(status)) => return signaled.map(|()| Some(status)),
                Ok(None) => {}
                Err(error) => {
                    let _ = self.force_stop();
                    return Err(error);
                }
            }
            if let Err(error) = signaled {
                let _ = self.force_stop();
                return Err(error);
            }
        }
        self.force_stop()
    }

    fn force_stop(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = &mut self.child else {
            return Ok(self.status);
        };
        let signaled = signal_group(child, Signal::SIGKILL).or_else(|_| child.kill());
        let status = self.wait_until(Instant::now() + OUTPUT_GRACE);
        if let Some(mut child) = self.child.take() {
            ACTIVE_GROUPS.lock().unwrap().remove(&child.id());
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        signaled.and(status)
    }

    fn wait_until(&mut self, deadline: Instant) -> io::Result<Option<ExitStatus>> {
        loop {
            if let Some(status) = self.poll()? {
                return Ok(Some(status));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            thread::sleep(left.min(POLL_INTERVAL));
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = self.force_stop();
    }
}

fn signal_group(child: &Child, signal: Signal) -> io::Result<()> {
    match killpg(Pid::from_raw(child.id() as i32), signal) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
fn poll_child(child: &mut Child) -> io::Result<Option<ExitStatus>> {
    use nix::sys::wait::{waitid, Id, WaitPidFlag, WaitStatus};

    let id = Id::Pid(Pid::from_raw(child.id() as i32));
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
    match waitid(id, flags) {
        Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::EINTR) => Ok(None),
        Ok(_) => {
            signal_group(child, Signal::SIGKILL)?;
            child.wait().map(Some)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(all(target_os = "linux", not(target_env = "uclibc"))))]
fn poll_child(child: &mut Child) -> io::Result<Option<ExitStatus>> {
    child.try_wait()
}

pub(crate) struct Capture {
    bytes: Arc<Mutex<VecDeque<u8>>>,
    cancel: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl Capture {
    pub(crate) fn start<R: Read + AsRawFd + Send + 'static>(pipe: Option<R>, tail: bool) -> Self {
        let bytes = Arc::new(Mutex::new(VecDeque::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let reader = pipe.and_then(|mut pipe| {
            let fd = pipe.as_raw_fd();
            let flags = OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL).ok()?);
            fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).ok()?;
            let bytes = bytes.clone();
            let cancel = cancel.clone();
            Some(thread::spawn(move || {
                let mut chunk = [0; 4096];
                while !cancel.load(Ordering::Relaxed) {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            let Ok(mut bytes) = bytes.lock() else { break };
                            let overflow = (bytes.len() + read).saturating_sub(OUTPUT_LIMIT);
                            if tail {
                                bytes.drain(..overflow);
                            }
                            bytes.extend(&chunk[..if tail { read } else { read - overflow }]);
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(POLL_INTERVAL)
                        }
                        Err(_) => break,
                    }
                }
            }))
        });
        Self {
            bytes,
            cancel,
            reader,
        }
    }

    pub(crate) fn snapshot(&self) -> Vec<u8> {
        self.bytes
            .lock()
            .map(|bytes| bytes.iter().copied().collect())
            .unwrap_or_default()
    }

    pub(crate) fn finish(&mut self, deadline: Instant) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        while !reader.is_finished() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(POLL_INTERVAL));
        }
        self.cancel.store(true, Ordering::Relaxed);
        if reader.is_finished() {
            let _ = reader.join();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    #[test]
    fn capture_finishes_while_the_writer_is_still_open() {
        let (reader, writer) = nix::unistd::pipe().unwrap();
        let mut writer = File::from(writer);
        let mut capture = Capture::start(Some(File::from(reader)), false);
        writer.write_all(b"sentinel").unwrap();
        let started = Instant::now();
        capture.finish(started + OUTPUT_GRACE);
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(capture.snapshot(), b"sentinel");
        drop(writer);
    }
}
