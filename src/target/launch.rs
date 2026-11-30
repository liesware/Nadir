use std::cell::RefCell;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use url::{Host, Url};

use crate::experiment::selectors::{parse_binding_value, BindingParseResult, Reference};
use crate::execution::deadline::{time_left, Deadline};
use crate::experiment::types::{CompositePart, Experiment, TargetConfig};
use crate::target::monitor::ProcessMonitor;
use crate::target::process::TERM_GRACE;
use crate::target::supervisor::{ManagedTarget, ProcessStatus, StartupError, StopError};

const STDERR_EXCERPT_LINES: usize = 20;

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("target: adapters.http.base_url must be an IP literal URL to start target.command")]
    Address,
    #[error("target: cannot use the experiment directory {path}: {error}")]
    Directory { path: String, error: std::io::Error },
    #[error("target.cwd: cannot use {path}: {error}")]
    WorkingDirectory { path: std::path::PathBuf, error: std::io::Error },
    #[error("target.command must specify a program")]
    Command,
    #[error(
        "target: {0} is already accepting connections; stop that service or remove the target block"
    )]
    AddressInUse(SocketAddr),
    #[error(
        "target: missing environment variable '{0}' (set it, or give a default with ${{env.{0}:-value}})"
    )]
    Environment(String),
    #[error("target: {0}")]
    Reference(String),
    #[error("target: {error}{stderr}")]
    Startup { error: StartupError, stderr: String },
}

pub struct RunningTarget {
    process: Rc<RefCell<ManagedTarget>>,
    secrets: Vec<String>,
}

pub(crate) struct PreparedTarget {
    address: SocketAddr,
    base_url: String,
    config: TargetConfig,
}

pub fn launch(
    config: &TargetConfig,
    base_url: &str,
    experiment_dir: &Path,
    secrets: Vec<String>,
) -> Result<RunningTarget, LaunchError> {
    PreparedTarget::prepare(config, base_url, experiment_dir)?.start(secrets, Deadline::default())
}

impl PreparedTarget {
    pub(crate) fn for_experiment(
        experiment: &Experiment,
        directory: &Path,
    ) -> Result<Option<Self>, LaunchError> {
        experiment.target.as_ref().map(|config| {
            let http = experiment.protocols.http.as_ref().ok_or(LaunchError::Address)?;
            Self::prepare(config, &http.base_url, directory)
        }).transpose()
    }

    fn prepare(config: &TargetConfig, base_url: &str, directory: &Path) -> Result<Self, LaunchError> {
        let address = socket_address(base_url).ok_or(LaunchError::Address)?;
        let directory = directory.canonicalize().map_err(|error| LaunchError::Directory {
            path: directory.display().to_string(),
            error,
        })?;
        let mut config = config.clone();
        for value in config.command.iter_mut().chain(config.env.values_mut()) {
            *value = expand(value, address.port())?;
        }
        if config.command.first().is_none_or(|program| program.trim().is_empty()) {
            return Err(LaunchError::Command);
        }

        let cwd = match &config.cwd {
            Some(cwd) => directory.join(cwd),
            None => directory,
        };
        let directory_error = |error| LaunchError::WorkingDirectory { path: cwd.clone(), error };
        if !cwd.metadata().map_err(directory_error)?.is_dir() {
            return Err(directory_error(std::io::ErrorKind::NotADirectory.into()));
        }
        config.cwd = Some(cwd.to_string_lossy().into_owned());
        Ok(Self { address, base_url: base_url.to_owned(), config })
    }

    pub(crate) fn ready_url(&self) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), self.config.ready.path)
    }

    pub(crate) fn start(self, secrets: Vec<String>, deadline: Deadline) -> Result<RunningTarget, LaunchError> {
        let Self { address, config, .. } = self;
        let expired = || LaunchError::Startup { error: StartupError::DeadlineExpired, stderr: String::new() };
        let (probe_at, _) = deadline.limit(Duration::from_millis(200));
        if TcpStream::connect_timeout(&address, time_left(probe_at).map_err(|_| expired())?).is_ok() {
            return Err(LaunchError::AddressInUse(address));
        }
        if deadline.expired() {
            return Err(expired());
        }
        let mut process = ManagedTarget::start(&config, address.port()).map_err(|error| LaunchError::Startup {
            error,
            stderr: String::new(),
        })?;
        let timeout = Duration::from_millis(config.ready.timeout_ms);
        if let Err(error) = process.wait_ready_before(address, &config.ready.path, timeout, deadline) {
            let (stop_at, _) = deadline.limit(TERM_GRACE);
            let _ = process.stop_with_grace(stop_at.saturating_duration_since(std::time::Instant::now()));
            return Err(LaunchError::Startup {
                error,
                stderr: stderr_excerpt(&process.stderr_tail(), &secrets),
            });
        }

        Ok(RunningTarget {
            process: Rc::new(RefCell::new(process)),
            secrets,
        })
    }
}

impl RunningTarget {
    pub fn monitor(&self) -> Box<dyn ProcessMonitor> {
        Box::new(SharedMonitor(self.process.clone()))
    }

    pub fn pid(&self) -> Option<u32> {
        self.process.borrow().pid()
    }

    pub fn finish(self, grace: Duration) -> (Option<String>, Result<(), StopError>) {
        self.finish_before(grace, Deadline::default())
    }

    pub(crate) fn finish_before(self, grace: Duration, run_deadline: Deadline) -> (Option<String>, Result<(), StopError>) {
        let mut process = self.process.borrow_mut();
        let (deadline, _) = run_deadline.limit(grace);
        let mut status = process.is_running();
        while status == ProcessStatus::Running && std::time::Instant::now() < deadline {
            std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()).min(Duration::from_millis(20)));
            status = process.is_running();
        }
        let (stop_at, _) = run_deadline.limit(TERM_GRACE);
        let stopped = process.stop_with_grace(stop_at.saturating_duration_since(std::time::Instant::now()));
        let report = match status {
            ProcessStatus::Exited { code, signal } => Some(format!(
                "target process exited unexpectedly ({}){}",
                describe_exit(code, signal),
                stderr_excerpt(&process.stderr_tail(), &self.secrets)
            )),
            _ => None,
        };
        (report, stopped)
    }
}

struct SharedMonitor(Rc<RefCell<ManagedTarget>>);

impl ProcessMonitor for SharedMonitor {
    fn status(&mut self) -> ProcessStatus {
        self.0.borrow_mut().is_running()
    }
}

fn expand(value: &str, port: u16) -> Result<String, LaunchError> {
    let parts = match parse_binding_value(&serde_json::Value::String(value.to_owned())) {
        BindingParseResult::Reference(reference) => vec![CompositePart::Reference(reference)],
        BindingParseResult::Composite(parts) => parts,
        BindingParseResult::Error(error) => return Err(LaunchError::Reference(error.to_string())),
        _ => return Ok(value.to_owned()),
    };
    let mut expanded = String::new();
    for part in parts {
        match part {
            CompositePart::Literal(text) => expanded.push_str(&text),
            CompositePart::Reference(Reference::TargetPort) => {
                expanded.push_str(&port.to_string())
            }
            CompositePart::Reference(Reference::Env { name, default }) => {
                let value = match (std::env::var(&name), default) {
                    (Ok(value), Some(default)) if value.is_empty() => default,
                    (Ok(value), _) => value,
                    (Err(std::env::VarError::NotPresent), Some(default)) => default,
                    (Err(_), _) => return Err(LaunchError::Environment(name)),
                };
                expanded.push_str(&value);
            }
            CompositePart::Reference(other) => {
                return Err(LaunchError::Reference(format!("{other} is not available here")))
            }
        }
    }
    Ok(expanded)
}

pub fn describe_exit(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown status".into(),
    }
}

fn socket_address(base_url: &str) -> Option<SocketAddr> {
    let url = Url::parse(base_url).ok()?;
    let ip = match url.host()? {
        Host::Ipv4(ip) => IpAddr::V4(ip),
        Host::Ipv6(ip) => IpAddr::V6(ip),
        Host::Domain(_) => return None,
    };
    Some(SocketAddr::new(ip, url.port_or_known_default()?))
}

fn stderr_excerpt(stderr: &[u8], secrets: &[String]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let start = lines.len().saturating_sub(STDERR_EXCERPT_LINES);
    let mut excerpt = format!("\n--- last {} lines of target stderr ---", lines.len() - start);
    for line in &lines[start..] {
        excerpt.push('\n');
        excerpt.push_str(&crate::inspect::redact(line, secrets));
    }
    excerpt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_the_target_address_from_base_url() {
        assert_eq!(
            socket_address("http://127.0.0.1:8080"),
            Some("127.0.0.1:8080".parse().unwrap())
        );
        assert_eq!(socket_address("http://[::1]:9000/api"), Some("[::1]:9000".parse().unwrap()));
        assert_eq!(socket_address("http://127.0.0.2"), Some("127.0.0.2:80".parse().unwrap()));
        assert_eq!(socket_address("http://localhost:8080"), None);
    }

    #[test]
    fn expands_port_and_environment_references() {
        assert_eq!(expand("--port=${target.port}", 8080).unwrap(), "--port=8080");
        assert_eq!(expand("plain", 1).unwrap(), "plain");
        assert_eq!(
            expand("${env.NADIR_TEST_SURELY_UNSET_VAR:-corrected}", 1).unwrap(),
            "corrected"
        );
        assert!(matches!(
            expand("${env.NADIR_TEST_SURELY_UNSET_VAR}", 1),
            Err(LaunchError::Environment(name)) if name == "NADIR_TEST_SURELY_UNSET_VAR"
        ));
        assert!(matches!(expand("${case.id}", 1), Err(LaunchError::Reference(_))));
    }

    #[test]
    fn stderr_excerpt_keeps_the_tail_and_hides_values() {
        let stderr: String = (1..=30).map(|n| format!("line {n}\n")).collect::<String>()
            + "password is hunter22\n";
        let excerpt = stderr_excerpt(stderr.as_bytes(), &["hunter22".into(), "1".into()]);
        assert!(excerpt.contains("last 20 lines"), "{excerpt}");
        assert!(!excerpt.contains("line 11\n"), "{excerpt}");
        assert!(excerpt.contains("line 30"), "{excerpt}");
        assert!(excerpt.ends_with("password is [hidden]"), "{excerpt}");
        assert!(excerpt.contains("line 21"), "{excerpt}");
        assert!(!excerpt.contains("hunter22"), "{excerpt}");
        assert_eq!(stderr_excerpt(b"", &[]), "");
    }
}
