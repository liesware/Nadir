pub(crate) mod checks;
pub(crate) mod resolve;
pub(crate) mod validate;
pub mod envfile;
pub mod spec;
pub mod envbreak;
pub mod osvalue;
mod process_diagnostic;

pub use process_diagnostic::{ProcessDiagnostic, ProcessStatusOperation};

use std::collections::HashMap;
use std::path::Path;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::adapters::{AdapterExecution, StepInput, StepProtocol};
use crate::adapters::files::jsonfile;
use crate::adapters::http::transport::{ReadinessFailure, ReadyProbe};
use crate::execution::runner::{RunError, StepOutcome};
use crate::experiment::cli_command::CliCommand;
use crate::workdir::Workdir;
use crate::experiment::types::{BindingValue, CliSetup, ReplacementValue, ServiceConfig, Step};
use crate::inspect::{Control, RequestTemplate, RequestView, ResponseView};
use crate::experiment::selectors::ObservationSelector;
use crate::observation::{ObservationError, SelectedValue, StepObservation};
use serde_json::Value;

use crate::execution::deadline::Deadline;
use crate::target::process::{Capture, ProcessGroup, OUTPUT_GRACE, TERM_GRACE};

#[derive(Debug, Clone)]
pub struct CliObservation {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub ready: Option<bool>,
    pub stopped_code: Option<i32>,
    pub process_diagnostic: Option<ProcessDiagnostic>,
}

impl CliObservation {
    pub(crate) fn exit_diagnostic(&self) -> Option<&ProcessDiagnostic> {
        if self.ready == Some(true) || self.timed_out {
            return None;
        }
        self.process_diagnostic.as_ref()
    }

    pub(crate) fn is_incomplete(&self) -> bool {
        self.timed_out || matches!(
            self.exit_diagnostic(),
            Some(ProcessDiagnostic::SpawnError { .. } | ProcessDiagnostic::StatusError { .. })
        )
    }

    pub(crate) fn incomplete_label(&self) -> Option<&'static str> {
        if self.timed_out {
            return Some("process_timeout");
        }
        matches!(self.process_diagnostic, Some(ProcessDiagnostic::SpawnError { .. })).then_some("process_spawn_error")
    }

    pub(crate) fn select(&self, selector: &ObservationSelector) -> SelectedValue {
        let present = SelectedValue::Present;
        match selector {
            ObservationSelector::ProcessExitCode => present(Value::from(self.exit_code)),
            ObservationSelector::ProcessStdout => present(Value::String(self.stdout.clone())),
            ObservationSelector::ProcessStdoutJson(path) => crate::formats::json::decode(self.stdout.trim().as_bytes())
                .ok()
                .and_then(|root| crate::formats::json::select(&root, path))
                .map_or(SelectedValue::Missing, present),
            ObservationSelector::ProcessStderr => present(Value::String(self.stderr.clone())),
            ObservationSelector::ProcessTimedOut => present(Value::Bool(self.timed_out)),
            ObservationSelector::ProcessReady => self.ready.map_or(SelectedValue::Missing, |ready| present(Value::Bool(ready))),
            ObservationSelector::ProcessStoppedCode => self.stopped_code.map_or(SelectedValue::Missing, |code| present(Value::from(code))),
            _ => SelectedValue::Unavailable(ObservationError::NoResponse),
        }
    }
}

pub(crate) struct CliStepProtocol {
    timeout: Duration,
}

impl CliStepProtocol {
    pub(crate) fn prepare(
        timeout_ms: u64,
    ) -> Self {
        Self {
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    #[cfg(test)]
    fn execute_command(&self, command: &[String], env: &HashMap<String, String>) -> (i32, String, String, bool) {
        let command = CliCommand::parse(Some(command)).unwrap();
        let execution = self.run(command, env, Path::new(""), None, None, Deadline::default());
        let StepObservation::Cli(observation) = execution.result.unwrap() else { unreachable!() };
        (observation.exit_code, observation.stdout, observation.stderr, observation.timed_out)
    }

    fn run(
        &self,
        command: CliCommand<'_>,
        env: &HashMap<String, String>,
        experiment_dir: &Path,
        cwd: Option<&Path>,
        service: Option<&ServiceConfig>,
        run_deadline: Deadline,
    ) -> AdapterExecution {
        let (program, args) = command.parts();
        let mut process = Command::new(crate::workdir::program_path(program, experiment_dir));
        let env = env.iter().map(|(name, value)| (name, osvalue::decode(value)));
        process.args(args).env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            process.current_dir(cwd);
        }
        if run_deadline.expired() {
            return AdapterExecution::deadline_expired();
        }
        let mut group = match ProcessGroup::spawn(&mut process) {
            Ok(group) => group,
            Err(error) => {
                let message = format!("could not start '{program}': {error}");
                let diagnosis = ProcessDiagnostic::SpawnError {
                    message: message.clone(),
                    os_error: error.raw_os_error(),
                };
                let observation = Outcome::Finished(Err(diagnosis))
                    .observe(service.is_some(), String::new(), message);
                return cli_attempt(Ok(observation), None);
            }
        };
        let child = group.child_mut().expect("new process group has a child");
        let mut stdout = Capture::start(child.stdout.take(), false);
        let mut stderr = Capture::start(child.stderr.take(), false);
        let timeout = service.map_or(self.timeout, |service| service.ready_timeout);
        let (deadline, run_limited) = run_deadline.limit(timeout);
        let ready_probe = service.map(|service| {
            ReadyProbe::new(service.ready_url.clone(), service.tls_skip_verify)
        });
        let mut last_probe = Instant::now() - Duration::from_secs(1);
        let mut readiness_failure = None;
        let outcome = loop {
            if run_limited && Instant::now() >= deadline {
                let _ = group.stop(Duration::ZERO);
                break None;
            }
            match group.poll() {
                Ok(Some(status)) => break Some(Outcome::Finished(Ok(status))),
                Ok(None) => {}
                Err(error) => {
                    let _ = group.stop(Duration::ZERO);
                    break Some(Outcome::Finished(Err(ProcessDiagnostic::status_error(
                        ProcessStatusOperation::TryWait, error,
                    ))));
                }
            }
            if Instant::now() >= deadline {
                break Some(Outcome::TimedOut(stop_group(&mut group, Duration::ZERO)));
            }
            if let Some(probe) = &ready_probe {
                if last_probe.elapsed() >= Duration::from_millis(50) {
                    last_probe = Instant::now();
                    match probe.check(deadline) {
                        Some(Ok(())) => {
                            readiness_failure = None;
                            let (stop_at, limited) = run_deadline.limit(TERM_GRACE);
                            let status = stop_group(&mut group, stop_at.saturating_duration_since(Instant::now()));
                            if limited && run_deadline.expired() {
                                break None;
                            }
                            break Some(Outcome::Ready(status));
                        }
                        Some(Err(failure)) => readiness_failure = Some(failure),
                        None => {}
                    }
                }
            }
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(5)));
        };
        let output_deadline = Instant::now() + OUTPUT_GRACE;
        stdout.finish(output_deadline);
        stderr.finish(output_deadline);
        if matches!(outcome, Some(Outcome::Finished(_))) {
            readiness_failure = None;
        }
        cli_attempt(outcome.map(|outcome| outcome.observe(
            service.is_some(),
            String::from_utf8_lossy(&stdout.snapshot()).into_owned(),
            String::from_utf8_lossy(&stderr.snapshot()).into_owned(),
        )).ok_or(StepOutcome::DeadlineExpired), readiness_failure)
    }
}

fn cli_attempt(
    observation: Result<CliObservation, StepOutcome>,
    readiness_failure: Option<ReadinessFailure>,
) -> AdapterExecution {
    AdapterExecution {
        result: observation.map(StepObservation::Cli),
        requests_sent: 1,
        request_diagnostic: None,
        readiness_failure,
        sent: None,
    }
}

enum Outcome {
    Finished(Result<ExitStatus, ProcessDiagnostic>),
    TimedOut(Result<ExitStatus, ProcessDiagnostic>),
    Ready(Result<ExitStatus, ProcessDiagnostic>),
}

impl Outcome {
    fn observe(self, is_service: bool, stdout: String, stderr: String) -> CliObservation {
        let (status, timed_out, ready) = match self {
            Self::Finished(status) => (status.map(Some), false, is_service.then_some(false)),
            Self::TimedOut(status) => (status.map(|_| None), true, is_service.then_some(false)),
            Self::Ready(status) => (status.map(Some), false, Some(true)),
        };
        let (exit_code, process_diagnostic) = match status {
            Ok(Some(status)) => (
                status.code().unwrap_or(-1),
                status.signal().map(|signal| ProcessDiagnostic::Signaled { signal }),
            ),
            Err(error) => (-1, Some(error)),
            Ok(None) => (-1, None),
        };
        CliObservation {
            exit_code,
            stdout,
            stderr,
            timed_out,
            ready,
            stopped_code: (ready == Some(true)).then_some(exit_code),
            process_diagnostic,
        }
    }
}

fn stop_group(group: &mut ProcessGroup, grace: Duration) -> Result<ExitStatus, ProcessDiagnostic> {
    group.stop(grace).and_then(|status| {
        status.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "process still stopping"))
    }).map_err(|error| ProcessDiagnostic::status_error(ProcessStatusOperation::Wait, error))
}

fn cli_workdir(setup: &CliSetup, files: &[(String, String)]) -> std::io::Result<Workdir> {
    let workdir = Workdir::create("nadir-cli", &setup.dir, files)?;
    std::fs::write(workdir.path().join(spec::REGULAR_FILE), b"nadir")?;
    let unreadable = workdir.path().join(spec::UNREADABLE_FILE);
    std::fs::write(&unreadable, b"nadir")?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))?;
    Ok(workdir)
}

fn summary(observation: &CliObservation) -> String {
    if observation.ready == Some(true) {
        return match &observation.process_diagnostic {
            Some(ProcessDiagnostic::Signaled { signal }) => format!("ready, stopped by signal {signal}"),
            Some(error) => format!("ready · {error}"),
            None => format!("ready, stopped with {}", observation.stopped_code.unwrap_or(-1)),
        };
    }

    let last = observation
        .stderr
        .lines()
        .rev()
        .chain(observation.stdout.lines().rev())
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let output = if last.is_empty() { String::new() } else { format!(" · {last}") };
    if observation.timed_out {
        let timeout = if observation.ready.is_some() {
            "not ready before the timeout (killed)"
        } else {
            "timed out (killed)"
        };
        let diagnosis = observation.process_diagnostic.as_ref()
            .map_or_else(String::new, |diagnosis| format!(" · {diagnosis}"));
        return format!("{timeout}{diagnosis}{output}");
    }
    let termination = observation.process_diagnostic.as_ref()
        .map_or_else(|| format!("exited {}", observation.exit_code), ToString::to_string);
    let before_ready = if observation.ready.is_some() { " before ready" } else { "" };
    if matches!(observation.process_diagnostic, Some(ProcessDiagnostic::SpawnError { .. })) {
        return termination;
    }
    format!("{termination}{before_ready}{output}")
}

impl StepProtocol for CliStepProtocol {
    fn execute(&mut self, step: &Step, input: StepInput<'_>) -> Result<AdapterExecution, RunError> {
        let command = CliCommand::parse(step.cli().and_then(|cli| cli.command.as_deref()))
            .map_err(|error| RunError::Infrastructure(format!("step '{}': {error}", step.id)))?;

        let base_env: HashMap<String, String> = step.env_config().cloned().unwrap_or_default();

        let mut env = base_env.clone();
        for binding in input.bindings {
            if let (crate::experiment::selectors::InputSelector::EnvVar(name), BindingValue::Literal(value)) =
                (&binding.selector, &binding.value)
            {
                let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                env.insert(name.clone(), text);
            }
        }
        let before_changes = env.clone();
        for (selector, value) in input.replacements {
            if jsonfile::is_file_selector(selector) {
                continue;
            }
            match value {
                ReplacementValue::JsonString(text) => {
                    env.insert(selector.clone(), text.clone());
                }
                ReplacementValue::Absent => {
                    env.remove(selector);
                }
                _ => {
                    return Ok(AdapterExecution::input_error(format!(
                        "envar replacement for '{selector}' must be a string"
                    )));
                }
            }
        }

        let setup = step.cli().map(|cli| cli.setup.clone()).unwrap_or_default();
        let workdir = match &setup.workdir_copy {
            Some(files) => match cli_workdir(&setup, files) {
                Ok(workdir) => Some(workdir),
                Err(error) => return Ok(AdapterExecution::input_error(format!("workdir: {error}"))),
            },
            None => None,
        };
        if let Some(workdir) = workdir.as_ref() {
            for mutator in &step.mutators {
                let crate::experiment::types::MutatorDecl::Envar { variables, .. } = mutator else {
                    continue;
                };
                for variable in variables {
                    let crate::experiment::types::EnvarVariableRule::Spec(rule) = &variable.rule else {
                        continue;
                    };
                    let Some(base_value) = before_changes.get(&variable.name) else {
                        continue;
                    };
                    if spec::prepared(&rule.kind).is_empty() {
                        continue;
                    }
                    if let Err(error) = spec::prepare(workdir.path(), &variable.name, rule, base_value) {
                        return Ok(AdapterExecution::input_error(format!("workdir: {error}")));
                    }
                }
            }
        }
        let file_changes = match jsonfile::changes(step, input.replacements, input.json_example) {
            Ok(changes) => changes,
            Err(error) => return Ok(AdapterExecution::input_error(format!("json file: {error}"))),
        };
        if !file_changes.is_empty() {
            let Some(workdir) = workdir.as_ref() else {
                return Ok(AdapterExecution::input_error("json file: the step has no workdir.copy".into()));
            };
            for change in &file_changes {
                if let Err(error) = std::fs::write(workdir.path().join(&change.file), &change.contents) {
                    return Ok(AdapterExecution::input_error(format!("json file {}: {error}", change.file)));
                }
            }
        }
        let broken = if let Some(super::Breakage::EnvFile(prepared)) = input.breakage {
            let evidence = prepared.evidence();
            let Some(workdir) = workdir.as_ref() else {
                return Ok(AdapterExecution::input_error(format!(
                    "envfile case '{}' is not declared for this step", evidence.name
                )));
            };
            if let Err(error) = prepared.write_to(workdir.path()) {
                return Ok(AdapterExecution::input_error(format!("envfile: {error}")));
            }
            Some(evidence)
        } else {
            None
        };
        let cwd = workdir.as_ref().map(|workdir| workdir.path().to_path_buf()).or_else(|| {
            (!setup.dir.as_os_str().is_empty()).then(|| setup.dir.clone())
        });

        let mut inspection = input.inspection;
        if let Some(inspection) = inspection.as_mut() {
            let mut lines = vec![command.to_string()];
            if let Some(evidence) = broken {
                let at = match evidence.location {
                    envbreak::Location::Line(line) => format!("line {line}"),
                    envbreak::Location::File => "the whole file".into(),
                };
                lines.push(format!("{}: {}   ({at})", evidence.file, evidence.name));
            }
            for change in &file_changes {
                lines.extend(change.notes.iter().map(|note| format!("{}: {note}", change.file)));
            }
            for (name, _) in input.replacements.iter().filter(|(name, _)| !jsonfile::is_file_selector(name)) {
                let old = before_changes.get(name).map_or("(unset)".to_owned(), |value| format!("{value:?}"));
                let new = env.get(name).map(|value| format!("{:?}", osvalue::display(value)));
                lines.push(crate::inspect::change_line(name, new.as_deref(), Some(&old), "unset"));
            }
            let view = RequestView {
                method: String::new(),
                target: String::new(),
                host: String::new(),
                headers: Vec::new(),
                body: None,
                raw: Some(lines.join("\r\n").into_bytes()),
            };
            if inspection.inspector.before_send(step, &view, &inspection.secrets) == Control::Stop {
                return Err(RunError::StoppedByUser);
            }
        }

        let execution = self.run(
            command, &env, &setup.dir, cwd.as_deref(), setup.service.as_ref(), input.deadline,
        );
        drop(workdir);
        if let (Some(inspection), Ok(StepObservation::Cli(observation))) =
            (inspection.as_mut(), &execution.result)
        {
            inspection.inspector.after_send(step, &ResponseView::Process { summary: summary(observation) }, &inspection.secrets);
        }
        Ok(execution)
    }

    fn accepts_authorization(&self, _value: &str) -> bool {
        true
    }

    fn baseline_value(&self, step: &Step, selector: &str) -> Option<ReplacementValue> {
        if jsonfile::is_file_selector(selector) {
            return jsonfile::baseline_value(step, selector);
        }
        step.env_config()?.get(selector).filter(|v| !v.contains("${")).map(|v| {
            ReplacementValue::JsonString(v.clone())
        })
    }

    fn accepts_variant(&self, step: &Step, selector: &str, _value: &ReplacementValue) -> bool {
        jsonfile::is_file_selector(selector)
            || step.env_config().is_some_and(|env| env.contains_key(selector))
    }

    fn contract_fingerprint(&self) -> Option<[u8; 32]> {
        None
    }

    fn request_template(&self, step: &Step) -> Option<RequestTemplate> {
        use crate::experiment::types::{EnvarVariableRule, MutatorDecl};
        let command = CliCommand::parse(step.cli().and_then(|cli| cli.command.as_deref())).ok()?;
        let mut lines = vec![command.to_string()];
        let mut notes = Vec::new();
        for mutator in &step.mutators {
            let MutatorDecl::Envar { variables, skipped } = mutator else {
                continue;
            };
            let mut modes: Vec<&str> = Vec::new();
            let (mut cases, mut random) = (0, false);
            let (mut lengths, mut files) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
            for variable in variables {
                let mode = match &variable.rule {
                    EnvarVariableRule::Fixed(_) => {
                        cases += 1;
                        "value"
                    }
                    EnvarVariableRule::Values(values) => {
                        cases += values.len();
                        "values"
                    }
                    EnvarVariableRule::Text(generator) => {
                        random = true;
                        if let Some((below, _, max)) = generator.bounds() {
                            lengths.insert(format!("length ~{below}, max {max}"));
                        }
                        if let Some(count) = generator.flips() {
                            lengths.insert(count.description("of the original"));
                        }
                        generator.alphabet.name()
                    }
                    EnvarVariableRule::File { path, lines, .. } => {
                        cases += lines.len();
                        files.insert(path.clone());
                        "file"
                    }
                    EnvarVariableRule::Spec(rule) => {
                        cases += spec::cases_for(&variable.name, rule, step.env_config()).len();
                        "spec"
                    }
                    EnvarVariableRule::Absent => {
                        cases += 1;
                        "absent"
                    }
                    EnvarVariableRule::Catalog { unconstrained } => {
                        cases += crate::mutation::envar_catalog(*unconstrained).len();
                        if *unconstrained { "unconstrained" } else { "edge_cases" }
                    }
                };
                if !modes.contains(&mode) {
                    modes.push(mode);
                }
            }
            let marker = format!("{{{{{}}}}}", modes.join("|"));
            let mut count = match (cases, random) {
                (0, _) => "random values".to_owned(),
                (1, false) => "1 case".to_owned(),
                (n, false) => format!("{n} cases"),
                (n, true) => format!("{n} cases + random values"),
            };
            for detail in files.iter().map(|path| format!("from {path}")).chain(lengths) {
                count.push_str(&format!(", {detail}"));
            }
            match variables.as_slice() {
                [] => {}
                [only] => lines.push(format!("{}={marker}   ({count})", only.name)),
                _ => {
                    lines.push(format!("for VAR in {} variables, one per case ({count}):", variables.len()));
                    lines.push(format!("  VAR={marker}"));
                }
            }
            notes.extend(group_skipped(skipped));
        }
        for mutator in &step.mutators {
            if let MutatorDecl::EnvFile { file, cases, .. } = mutator {
                lines.push(format!("{file}: {{{{envfile}}}}   ({} cases)", cases.len()));
            }
        }
        lines.extend(jsonfile::template_lines(step));
        let setup = step.cli().map(|cli| cli.setup.clone()).unwrap_or_default();
        let mut literal: Vec<(&String, &String)> = step
            .env_config()
            .into_iter()
            .flatten()
            .filter(|(name, _)| !setup.from_env_file.contains(name))
            .collect();
        literal.sort();
        lines.extend(literal.into_iter().map(|(name, value)| format!("{name}={value:?}")));
        let from_file = setup.from_env_file.len();
        if let (Some(file), true) = (&setup.env_file, from_file > 0) {
            lines.push(format!("(+{from_file} variables from {file})"));
        }
        if let Some(service) = &setup.service {
            let origin = crate::adapters::http::transport::origin_label(&service.ready_url);
            notes.push(format!("service: ready at {origin} within {} ms", service.ready_timeout.as_millis()));
        }
        Some(RequestTemplate {
            step_id: step.id.clone(),
            request: RequestView {
                method: String::new(),
                target: String::new(),
                host: String::new(),
                headers: Vec::new(),
                body: None,
                raw: Some(lines.join("\r\n").into_bytes()),
            },
            notes,
        })
    }
}

fn group_skipped(skipped: &[String]) -> Vec<String> {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for reason in skipped {
        let (name, condition) = reason.split_once(" (").map_or((reason.as_str(), ""), |(n, c)| (n, c));
        match groups.iter_mut().find(|(known, _)| *known == condition) {
            Some((_, names)) => names.push(name),
            None => groups.push((condition, vec![name])),
        }
    }
    groups
        .into_iter()
        .map(|(condition, names)| match condition {
            "" => format!("skipped: {}", names.join(", ")),
            condition => format!("skipped: {} ({condition}", names.join(", ")),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_variables_are_grouped_by_condition() {
        let skipped = [
            "CERT (used when MODE=prod)".to_owned(),
            "KEY (used when MODE=prod)".to_owned(),
            "DSN (used when STORAGE=postgres)".to_owned(),
        ];
        assert_eq!(
            group_skipped(&skipped),
            ["skipped: CERT, KEY (used when MODE=prod)", "skipped: DSN (used when STORAGE=postgres)"]
        );
    }

    #[test]
    fn captures_exit_code_zero() {
        let proto = CliStepProtocol::prepare(5000);
        let (code, stdout, _stderr, timed_out) = proto.execute_command(
            &["echo".into(), "hello".into()],
            &std::collections::HashMap::new(),
        );
        assert_eq!(code, 0, "exit code");
        assert!(stdout.contains("hello"), "stdout: {stdout}");
        assert!(!timed_out, "timed_out");
    }

    #[test]
    fn captures_nonzero_exit() {
        let proto = CliStepProtocol::prepare(5000);
        let (code, _, _, _) = proto.execute_command(
            &["sh".into(), "-c".into(), "exit 42".into()],
            &std::collections::HashMap::new(),
        );
        assert_eq!(code, 42, "exit code");
    }

    #[test]
    fn reports_missing_executable() {
        let proto = CliStepProtocol::prepare(5000);
        let (code, _, stderr, timed_out) = proto.execute_command(
            &["nonexistent_command_xyz".into()],
            &std::collections::HashMap::new(),
        );
        assert_eq!(code, -1, "exit code");
        assert!(!timed_out, "timed_out");
        assert!(stderr.contains("could not start 'nonexistent_command_xyz'"), "{stderr}");
    }

    #[test]
    fn observation_errors_retain_operation_and_preserve_ready_or_timeout() {
        let errno = nix::errno::Errno::ECHILD as i32;
        let poll_error = ProcessDiagnostic::status_error(
            ProcessStatusOperation::TryWait,
            std::io::Error::from_raw_os_error(errno),
        );
        let wait_error = ProcessDiagnostic::status_error(
            ProcessStatusOperation::Wait,
            std::io::Error::other("failed to collect test-secret"),
        );
        let run = Outcome::Finished(Err(poll_error)).observe(true, "previous output".into(), String::new());
        assert_eq!((run.exit_code, run.ready, run.stopped_code), (-1, Some(false), None));
        assert!(matches!(
            run.exit_diagnostic(),
            Some(ProcessDiagnostic::StatusError { operation: ProcessStatusOperation::TryWait, os_error: Some(code), .. })
                if *code == errno
        ));
        assert!(summary(&run).contains("could not observe process status (try_wait)"));
        assert_eq!(run.stdout, "previous output");

        let ready = Outcome::Ready(Err(wait_error.clone())).observe(true, String::new(), String::new());
        assert_eq!((ready.exit_code, ready.ready, ready.stopped_code), (-1, Some(true), Some(-1)));
        assert!(ready.exit_diagnostic().is_none());
        assert!(summary(&ready).starts_with("ready · could not observe process status (wait)"));

        let stopped = Outcome::Ready(Ok(ExitStatus::from_raw(nix::sys::signal::Signal::SIGTERM as i32)))
            .observe(true, String::new(), String::new());
        assert_eq!((stopped.exit_code, stopped.ready, stopped.stopped_code), (-1, Some(true), Some(-1)));
        assert_eq!(summary(&stopped), "ready, stopped by signal 15");
        assert!(stopped.exit_diagnostic().is_none());

        let timeout = Outcome::TimedOut(Err(wait_error)).observe(false, String::new(), String::new());
        assert_eq!(timeout.exit_code, -1);
        assert!(timeout.timed_out && timeout.exit_diagnostic().is_none());
        let response = ResponseView::Process { summary: summary(&timeout) };
        let shown = crate::inspect::render_response(&response, &["test-secret".into()], 160);
        assert!(shown.contains("timed out (killed)") && shown.contains("(wait)"), "{shown}");
        assert!(shown.contains("[hidden]") && !shown.contains("test-secret"), "{shown}");
    }

    #[test]
    fn respects_timeout() {
        let proto = CliStepProtocol::prepare(50);
        let (code, _, _, timed_out) = proto.execute_command(
            &["/bin/sleep".into(), "10".into()],
            &std::collections::HashMap::new(),
        );
        assert!(timed_out, "should have timed out");
        assert_eq!(code, -1);
    }

    #[test]
    fn env_isolation_overrides_base() {
        let proto = CliStepProtocol::prepare(5000);
        let mut env = std::collections::HashMap::new();
        env.insert("NADIR_TEST_VAR".into(), "modified".into());
        let (code, stdout, _, _) = proto.execute_command(
            &["sh".into(), "-c".into(), "echo $NADIR_TEST_VAR".into()],
            &env,
        );
        assert_eq!(code, 0);
        assert!(stdout.contains("modified"), "stdout: {stdout}");
    }
}
    #[cfg(target_os = "linux")]
    #[test]
    fn captures_output_and_stops_descendants_when_the_leader_exits_or_times_out() {
        for (script, timed_out) in [
            ("/bin/sleep 5 & echo $!; echo sentinel >&2; exit 7", false),
            ("/bin/sleep 5 & echo $!; echo sentinel >&2; wait", true),
        ] {
            let adapter = CliStepProtocol::prepare(250);
            let started = Instant::now();
            let (code, stdout, stderr, timeout) = adapter.execute_command(
                &["/bin/sh".into(), "-c".into(), script.into()],
                &HashMap::new(),
            );
            assert_eq!(timeout, timed_out);
            assert_eq!(code, if timed_out { -1 } else { 7 });
            assert_eq!(stderr.trim(), "sentinel");
            assert!(started.elapsed() < Duration::from_secs(2));
            let pid: u32 = stdout.trim().parse().unwrap();
            let proc_stat = format!("/proc/{pid}/stat");
            let stopped_by = Instant::now() + Duration::from_millis(500);
            loop {
                let running = std::fs::read_to_string(&proc_stat).is_ok_and(|stat| {
                    stat.rsplit_once(") ").is_some_and(|(_, tail)| !tail.starts_with('Z'))
                });
                if !running {
                    break;
                }
                assert!(Instant::now() < stopped_by, "descendant still running: {pid}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
