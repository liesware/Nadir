use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::execution::deadline::{time_left, write_until, Deadline};
use crate::experiment::types::TargetConfig;
use crate::target::process::{Capture, ProcessGroup, OUTPUT_GRACE, TERM_GRACE};

pub const TARGET_PORT_REFERENCE: &str = "${target.port}";

#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error("DeadlineExpired while starting the target")]
    DeadlineExpired,
    #[error("failed to spawn process: {0}")]
    Spawn(std::io::Error),
    #[error("target not ready after {0:?}")]
    NotReady(Duration),
    #[error("target exited during readiness check")]
    ExitedDuringStartup,
    #[error("target startup I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum StopError {
    #[error("failed to signal process: {0}")]
    Signal(String),
    #[error("failed to wait for process: {0}")]
    Wait(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessStatus {
    Running,
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    Unknown,
}

pub struct ManagedTarget {
    process: ProcessGroup,
    pid: Option<u32>,
    stderr: Capture,
    generation: u32,
}

impl ManagedTarget {
    pub fn start(config: &TargetConfig, port: u16) -> Result<Self, StartupError> {
        if config.command.is_empty() {
            return Err(StartupError::Spawn(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "empty command",
            )));
        }

        let port = port.to_string();
        let substitute = |value: &str| value.replace(TARGET_PORT_REFERENCE, &port);

        let mut program = substitute(&config.command[0]);
        if let Some(cwd) = &config.cwd {
            let path = Path::new(&program);
            if program.contains('/') && path.is_relative() {
                program = Path::new(cwd).join(path).to_string_lossy().into_owned();
            }
        }

        let mut cmd = Command::new(&program);
        cmd.args(config.command[1..].iter().map(|arg| substitute(arg)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        if let Some(ref cwd) = config.cwd {
            cmd.current_dir(cwd);
        }

        for (key, value) in &config.env {
            cmd.env(key, substitute(value));
        }

        let mut process = ProcessGroup::spawn(&mut cmd).map_err(StartupError::Spawn)?;
        let child = process.child_mut().expect("new process group has a child");
        let pid = Some(child.id());
        let stderr = Capture::start(child.stderr.take(), true);
        Ok(Self { process, pid, stderr, generation: 1 })
    }

    pub fn wait_ready(
        &mut self,
        address: SocketAddr,
        path: &str,
        timeout: Duration,
    ) -> Result<(), StartupError> {
        self.wait_ready_before(address, path, timeout, Deadline::default())
    }

    pub(crate) fn wait_ready_before(
        &mut self,
        address: SocketAddr,
        path: &str,
        timeout: Duration,
        run_deadline: Deadline,
    ) -> Result<(), StartupError> {
        let (deadline, run_limited) = run_deadline.limit(timeout);
        loop {
            if matches!(self.is_running(), ProcessStatus::Exited { .. }) {
                return Err(StartupError::ExitedDuringStartup);
            }
            if time_left(deadline).is_err() {
                return Err(if run_limited { StartupError::DeadlineExpired } else { StartupError::NotReady(timeout) });
            }
            if probe_ready_until(address, path, deadline) {
                return Ok(());
            }
            thread::sleep(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
        }
    }

    pub fn stop(&mut self) -> Result<(), StopError> {
        self.stop_with_grace(TERM_GRACE)
    }

    pub(crate) fn stop_with_grace(&mut self, grace: Duration) -> Result<(), StopError> {
        let result = self.process.stop(grace);
        self.pid = None;
        self.stderr.finish(Instant::now() + OUTPUT_GRACE);
        match result {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(StopError::Wait("process still stopping".into())),
            Err(error) => Err(StopError::Wait(error.to_string())),
        }
    }

    pub fn is_running(&mut self) -> ProcessStatus {
        match self.process.poll() {
            Ok(Some(status)) => exited_status(status),
            Ok(None) if self.pid.is_some() => ProcessStatus::Running,
            _ => ProcessStatus::Unknown,
        }
    }

    pub fn stderr_tail(&self) -> Vec<u8> {
        self.stderr.snapshot()
    }

    pub fn restart(
        &mut self,
        config: &TargetConfig,
        address: SocketAddr,
        ready_path: &str,
        ready_timeout: Duration,
    ) -> Result<(), StartupError> {
        let _ = self.stop();
        let generation = self.generation + 1;

        *self = Self::start(config, address.port())?;
        self.generation = generation;
        self.wait_ready(address, ready_path, ready_timeout)?;

        Ok(())
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }
}

impl Drop for ManagedTarget {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn exited_status(status: ExitStatus) -> ProcessStatus {
    ProcessStatus::Exited { code: status.code(), signal: status.signal() }
}

pub(crate) fn probe_ready_until(address: SocketAddr, path: &str, deadline: Instant) -> bool {
    fn probe(address: SocketAddr, path: &str, deadline: Instant) -> std::io::Result<bool> {
        let mut stream = TcpStream::connect_timeout(
            &address, time_left(deadline)?.min(Duration::from_millis(100)),
        )?;
        let request = format!("GET {path} HTTP/1.0\r\nHost: {address}\r\nConnection: close\r\n\r\n");
        write_until(&mut stream, request.as_bytes(), deadline)?;
        let mut response = Vec::new();
        let mut buffer = [0u8; 256];
        while !response.contains(&b'\n') && response.len() < 1024 {
            stream.set_read_timeout(Some(time_left(deadline)?))?;
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => response.extend_from_slice(&buffer[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(is_success_status_line(&response))
    }
    let deadline = deadline.min(Instant::now() + Duration::from_millis(500));
    probe(address, path, deadline).unwrap_or(false)
}

fn is_success_status_line(response: &[u8]) -> bool {
    let text = String::from_utf8_lossy(response);
    let mut parts = text.lines().next().unwrap_or("").split_whitespace();
    let version = parts.next().unwrap_or("");
    let code = parts.next().unwrap_or("");
    version.starts_with("HTTP/")
        && code.len() == 3
        && code.starts_with('2')
        && code.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::PathBuf;

    fn fixture_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/python_api/server.py")
    }

    fn free_address() -> SocketAddr {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
    }

    fn make_config(mode: &str) -> TargetConfig {
        use crate::experiment::types::ReadyConfig;
        TargetConfig {
            command: vec![
                "python3".into(),
                "-I".into(),
                fixture_path().display().to_string(),
                "--port".into(),
                TARGET_PORT_REFERENCE.into(),
                "--mode".into(),
                mode.into(),
            ],
            ready: ReadyConfig {
                path: "/health".into(),
                timeout_ms: 10000,
            },
            coverage: None,
            cwd: None,
            env: {
                let mut env = std::collections::HashMap::new();
                env.insert(
                    "NADIR_FIXTURE_PASSWORD".into(),
                    "test-password".into(),
                );
                env
            },
        }
    }

    #[test]
    fn test_start_and_wait_ready() {
        let address = free_address();
        let config = make_config("corrected");
        let mut target = ManagedTarget::start(&config, address.port()).unwrap();
        assert!(matches!(target.is_running(), ProcessStatus::Running));

        let result = target.wait_ready(address, "/health", Duration::from_secs(10));
        assert!(result.is_ok(), "wait_ready failed: {:?}", result.err());

        target.stop().unwrap();
    }

    #[test]
    fn test_stop_and_status() {
        let address = free_address();
        let config = make_config("corrected");
        let mut target = ManagedTarget::start(&config, address.port()).unwrap();
        target.wait_ready(address, "/health", Duration::from_secs(10)).unwrap();

        target.stop().unwrap();
        assert_eq!(target.pid(), None);
        assert!(
            matches!(target.is_running(), ProcessStatus::Exited { .. }),
            "expected exited, got {:?}",
            target.is_running()
        );
        target.stop().unwrap();
        assert!(TcpStream::connect(address).is_err(), "port still open after stop");
    }

    #[test]
    fn test_stderr_capture() {
        let address = free_address();
        let config = make_config("corrected");
        let mut target = ManagedTarget::start(&config, address.port()).unwrap();
        target.wait_ready(address, "/health", Duration::from_secs(10)).unwrap();
        target.stop().unwrap();

        let stderr = target.stderr_tail();
        let text = String::from_utf8_lossy(&stderr);
        assert!(
            text.contains(&format!("listening on 127.0.0.1:{}", address.port())),
            "expected stderr to contain startup message, got: {}",
            text
        );
    }

    #[test]
    fn test_reports_exit_during_startup() {
        let address = free_address();
        let mut config = make_config("corrected");
        config.command = vec!["python3".into(), "-c".into(), "raise SystemExit(3)".into()];
        let mut target = ManagedTarget::start(&config, address.port()).unwrap();
        let result = target.wait_ready(address, "/health", Duration::from_secs(10));
        assert!(matches!(result, Err(StartupError::ExitedDuringStartup)), "{result:?}");
        assert_eq!(
            target.is_running(),
            ProcessStatus::Exited { code: Some(3), signal: None }
        );
    }

    #[test]
    fn test_startup_error_invalid_command() {
        let config = TargetConfig {
            command: vec!["/nonexistent/binary".into()],
            ready: crate::experiment::types::ReadyConfig {
                path: "/health".into(),
                timeout_ms: 1000,
            },
            coverage: None,
            cwd: None,
            env: Default::default(),
        };
        let result = ManagedTarget::start(&config, 18083);
        assert!(result.is_err(), "expected startup error");
    }

    #[test]
    fn test_success_status_line() {
        assert!(is_success_status_line(b"HTTP/1.0 200 OK\r\n"));
        assert!(is_success_status_line(b"HTTP/1.1 204 No Content\r\n"));
        assert!(!is_success_status_line(b"HTTP/1.0 404 Not Found\r\nDate: 2026\r\n"));
        assert!(!is_success_status_line(b"HTTP/1.0 503 Service Unavailable\r\n"));
        assert!(!is_success_status_line(b"SSH-2.0-OpenSSH\r\n"));
        assert!(!is_success_status_line(b""));
    }
}
