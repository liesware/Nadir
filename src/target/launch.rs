use std::cell::RefCell;
use std::collections::BTreeMap;
use crate::adapters::http::transport::{check_destination, origin_label, ReadyProbe};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use url::{Host, Url};

use crate::experiment::selectors::{parse_binding_value, BindingParseResult, Reference};
use crate::execution::deadline::{time_left, Deadline};
use crate::experiment::types::{CompositePart, Experiment, TargetConfig, TargetRestart};
use crate::workdir::Workdir;
use crate::target::process::TERM_GRACE;
use crate::target::supervisor::{ManagedTarget, ProcessStatus, StartupError, StopError};

const STDERR_EXCERPT_LINES: usize = 20;

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("target: adapters.http.base_url must be an IP literal URL to start target.command")]
    Address,
    #[error("target.ready.path must be a complete path starting with one '/' and may include a query")]
    ReadyPath,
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
    #[error("target.workdir: {0}")]
    Workdir(std::io::Error),
    #[error("target.workdir state file '{file}' changed while preparing the target")]
    StateChanged { file: String },
    #[error("target: could not stop the previous process before restarting: {0}")]
    Stop(StopError),
}

pub struct RunningTarget {
    process: Rc<RefCell<ManagedTarget>>,
    secrets: Vec<String>,
    workdir: Option<Workdir>,
}

#[derive(Clone)]
pub(crate) struct PreparedTarget {
    address: SocketAddr,
    probe: ReadyProbe,
    config: TargetConfig,
    directory: std::path::PathBuf,
    state_fingerprints: Option<BTreeMap<String, String>>,
}

pub fn launch(
    config: &TargetConfig,
    base_url: &str,
    tls_skip_verify: bool,
    experiment_dir: &Path,
    secrets: Vec<String>,
) -> Result<RunningTarget, LaunchError> {
    let state_fingerprints = crate::workdir::target_state_fingerprints(config, experiment_dir)
        .map_err(LaunchError::Workdir)?;
    PreparedTarget::prepare(config, base_url, tls_skip_verify, experiment_dir, state_fingerprints)?
        .start(secrets, Deadline::default())
}

impl PreparedTarget {
    pub(crate) fn for_experiment(
        experiment: &Experiment,
        directory: &Path,
        state_fingerprints: Option<BTreeMap<String, String>>,
    ) -> Result<Option<Self>, LaunchError> {
        experiment.target.as_ref().map(|config| {
            let http = experiment.protocols.http.as_ref().ok_or(LaunchError::Address)?;
            Self::prepare(config, &http.base_url, http.tls_skip_verify, directory, state_fingerprints)
        }).transpose()
    }

    fn prepare(config: &TargetConfig, base_url: &str, tls_skip_verify: bool, directory: &Path,
        state_fingerprints: Option<BTreeMap<String, String>>,
    ) -> Result<Self, LaunchError> {
        let base = Url::parse(base_url).map_err(|_| LaunchError::Address)?;
        let ready_url = ready_probe_url(&base, &config.ready.path)?;
        let address = socket_address(&base).ok_or(LaunchError::Address)?;
        let directory = directory.canonicalize().map_err(|error| LaunchError::Directory {
            path: directory.display().to_string(),
            error,
        })?;
        let mut config = config.clone();
        for value in config.command.iter_mut().chain(config.env.values_mut()) {
            *value = expand(value, address.port())?;
        }
        let Some(program) = config.command.first_mut().filter(|program| !program.trim().is_empty()) else {
            return Err(LaunchError::Command);
        };
        let probe = ReadyProbe::new(ready_url, tls_skip_verify);
        if config.workdir_copy.is_some() {
            *program = crate::workdir::program_path(program, &directory);
            return Ok(Self { address, probe, config, directory, state_fingerprints });
        }

        let cwd = match &config.cwd {
            Some(cwd) => directory.join(cwd),
            None => directory.clone(),
        };
        let directory_error = |error| LaunchError::WorkingDirectory { path: cwd.clone(), error };
        if !cwd.metadata().map_err(directory_error)?.is_dir() {
            return Err(directory_error(std::io::ErrorKind::NotADirectory.into()));
        }
        config.cwd = Some(cwd.to_string_lossy().into_owned());
        Ok(Self { address, probe, config, directory, state_fingerprints })
    }

    pub(crate) fn restarts_each_case(&self) -> bool {
        self.config.restart == TargetRestart::EachCase
    }


    pub(crate) fn ready_url(&self) -> String {
        origin_label(self.probe.url())
    }

    pub(crate) fn start(&self, secrets: Vec<String>, deadline: Deadline) -> Result<RunningTarget, LaunchError> {
        let Self { address, probe, config, directory, state_fingerprints } = self;
        let address = *address;
        let workdir = config
            .workdir_copy
            .as_ref()
            .map(|files| Workdir::create("nadir-target", directory, files))
            .transpose()
            .map_err(LaunchError::Workdir)?;
        let mut config = config.clone();
        if let Some(workdir) = &workdir {
            for (file, expected) in state_fingerprints.iter().flatten() {
                let current = crate::workdir::fingerprint_file(&workdir.path().join(file))
                    .map_err(LaunchError::Workdir)?;
                if current != *expected {
                    return Err(LaunchError::StateChanged { file: file.clone() });
                }
            }
            config.cwd = Some(workdir.path().to_string_lossy().into_owned());
        }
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
        if let Err(error) = process.wait_ready_before(probe, timeout, deadline) {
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
            workdir,
        })
    }
}

impl RunningTarget {
    pub fn pid(&self) -> Option<u32> {
        self.process.borrow().pid()
    }

    pub fn finish(self, grace: Duration) -> (Option<String>, Result<(), StopError>) {
        let (exit, stopped) = self.finish_before(grace, Deadline::default());
        (exit.map(|exit| exit.message), stopped)
    }

    pub(crate) fn finish_before(self, grace: Duration, run_deadline: Deadline) -> (Option<TargetExit>, Result<(), StopError>) {
        let RunningTarget { process, secrets, workdir } = self;
        let finished = Self::stop(&process, &secrets, grace, run_deadline);
        drop(process);
        drop(workdir);
        finished
    }

    fn stop(
        process: &Rc<RefCell<ManagedTarget>>,
        secrets: &[String],
        grace: Duration,
        run_deadline: Deadline,
    ) -> (Option<TargetExit>, Result<(), StopError>) {
        let mut process = process.borrow_mut();
        let (deadline, _) = run_deadline.limit(grace);
        let mut status = process.is_running();
        while status == ProcessStatus::Running && std::time::Instant::now() < deadline {
            std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()).min(Duration::from_millis(20)));
            status = process.is_running();
        }
        let (stop_at, _) = run_deadline.limit(TERM_GRACE);
        let stopped = process.stop_with_grace(stop_at.saturating_duration_since(std::time::Instant::now()));
        let report = match status {
            ProcessStatus::Exited { code, signal } => Some(TargetExit {
                code,
                signal,
                message: format!(
                    "target process exited unexpectedly ({}){}",
                    describe_exit(code, signal),
                    stderr_excerpt(&process.stderr_tail(), secrets)
                ),
            }),
            _ => None,
        };
        (report, stopped)
    }
}

pub(crate) struct TargetExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub message: String,
}

pub(crate) struct TargetSession {
    prepared: PreparedTarget,
    running: Option<RunningTarget>,
    secrets: Vec<String>,
    has_run_a_case: bool,
}

impl TargetSession {
    pub(crate) fn workdir_path(&self) -> Option<std::path::PathBuf> {
        let workdir = self.running.as_ref()?.workdir.as_ref()?;
        Some(workdir.path().to_path_buf())
    }

    pub(crate) fn start(prepared: PreparedTarget, secrets: Vec<String>, deadline: Deadline) -> Result<Self, LaunchError> {
        let running = prepared.start(secrets.clone(), deadline)?;
        Ok(Self { prepared, running: Some(running), secrets, has_run_a_case: false })
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.running.as_ref().and_then(RunningTarget::pid)
    }

    pub(crate) fn restarts_each_case(&self) -> bool {
        self.prepared.restarts_each_case()
    }

    pub(crate) fn fresh_state(&self) -> Option<&'static str> {
        self.prepared.config.workdir_copy.as_ref().map(|_| self.prepared.config.state_policy())
    }

    pub(crate) fn status(&mut self) -> Option<ProcessStatus> {
        self.running.as_ref().map(|running| running.process.borrow_mut().is_running())
    }

    pub(crate) fn before_case(&mut self, deadline: Deadline) -> (Option<TargetExit>, Result<(), LaunchError>) {
        let first_case = !self.has_run_a_case;
        self.has_run_a_case = true;
        if first_case || !self.restarts_each_case() {
            return (None, Ok(()));
        }
        let (exit, stopped) = self.running.take().map_or((None, Ok(())), |running| {
            running.finish_before(Duration::ZERO, deadline)
        });
        let restarted = stopped.map_err(LaunchError::Stop)
            .and_then(|()| self.prepared.start(self.secrets.clone(), deadline))
            .map(|running| self.running = Some(running));
        (exit, restarted)
    }

    pub(crate) fn finish_before(self, grace: Duration, deadline: Deadline) -> (Option<TargetExit>, Result<(), StopError>) {
        match self.running {
            Some(running) => running.finish_before(grace, deadline),
            None => (None, Ok(())),
        }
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
                let raw = std::env::var(&name);
                let value = crate::execution::runner::environment_value(raw.as_deref(), default.as_deref())
                    .ok_or(LaunchError::Environment(name))?;
                expanded.push_str(value);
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

pub(crate) fn ready_probe_url(base: &Url, value: &str) -> Result<Url, LaunchError> {
    check_destination(base, false).map_err(|_| LaunchError::Address)?;
    let (path, query) = value.split_once('?').map_or((value, None), |(path, query)| (path, Some(query)));
    if !path.starts_with('/') || path.starts_with("//") || value.contains(['#', '\\'])
        || value.chars().any(char::is_control)
    {
        return Err(LaunchError::ReadyPath);
    }
    let mut ready = base.clone();
    ready.set_path(path);
    ready.set_query(query);
    ready.set_fragment(None);
    if ready.origin() != base.origin() || ready.path() != path || ready.query() != query {
        return Err(LaunchError::ReadyPath);
    }
    Ok(ready)
}

fn socket_address(url: &Url) -> Option<SocketAddr> {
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
    fn a_copy_that_changes_after_preparation_is_rejected_before_launch() {
        let directory = std::env::temp_dir().join(format!("nadir-target-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let source = directory.join("seed.txt");
        std::fs::write(&source, "original").unwrap();
        let config = TargetConfig {
            command: vec!["/nonexistent/test-program".into()],
            ready: crate::experiment::types::ReadyConfig { path: "/ready".into(), timeout_ms: 1000 },
            coverage: None,
            cwd: None,
            env: Default::default(),
            workdir_copy: Some(vec![("seed.txt".into(), "nested/state.txt".into())]),
            workdir_program_files: Vec::new(),
            restart: TargetRestart::EachCase,
        };
        let expected = crate::workdir::target_state_fingerprints(&config, &directory).unwrap();
        let target = PreparedTarget::prepare(&config, "http://127.0.0.1:9", false, &directory, expected).unwrap();
        std::fs::write(&source, "changed").unwrap();
        let result = target.start(Vec::new(), Deadline::default());
        std::fs::remove_dir_all(directory).unwrap();
        assert!(matches!(result, Err(LaunchError::StateChanged { file }) if file == "nested/state.txt"));
    }

    #[test]
    fn derives_the_target_address_from_base_url() {
        let address = |url| socket_address(&Url::parse(url).unwrap());
        assert_eq!(
            address("http://127.0.0.1:8080"),
            Some("127.0.0.1:8080".parse().unwrap())
        );
        assert_eq!(address("http://[::1]:9000/api"), Some("[::1]:9000".parse().unwrap()));
        assert_eq!(address("http://127.0.0.2"), Some("127.0.0.2:80".parse().unwrap()));
        assert_eq!(address("http://localhost:8080"), None);
    }

    #[test]
    fn uses_the_explicit_readiness_path_and_keeps_the_origin() {
        let base = Url::parse("https://[::1]:9443/api?base-query#base-fragment").unwrap();
        for (value, path, query) in [
            ("/health", "/health", None),
            ("/api/health?check=1", "/api/health", Some("check=1")),
            ("/", "/", None),
        ] {
            let ready = ready_probe_url(&base, value).unwrap();
            assert_eq!(ready.origin(), base.origin());
            assert_eq!(ready.path(), path);
            assert_eq!(ready.query(), query);
            assert_eq!(ready.fragment(), None);
            assert_eq!(origin_label(&ready), "https://[::1]:9443");
        }
        for invalid in ["", "health", "/a/../health", "/health#anchor"] {
            assert!(matches!(ready_probe_url(&base, invalid), Err(LaunchError::ReadyPath)));
        }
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
