mod args;
mod debugger;
mod incidents;
mod progress;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;

use crate::artifacts::regression_record;
use crate::evaluation::case::RunStatus;
use crate::execution::runner::StepOutcome;
use crate::execution::deadline::Deadline;
use crate::execution::WorkflowRunner;
use crate::experiment::types::ExplorationStrategy;
use crate::exploration::{self, RunBudget};
use crate::target::launch::PreparedTarget;
use crate::{config, replay, reporting, storage, target};

pub enum Exit {
    Success = 0,
    Fail = 1,
    Usage = 2,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit as u8)
    }
}

pub fn run() -> ExitCode {
    let command = match args::Cli::try_parse() {
        Ok(cli) => cli.command,
        Err(error) => {
            let exit = if error.use_stderr() {
                Exit::Usage
            } else {
                Exit::Success
            };
            let _ = error.print();
            return exit.into();
        }
    };

    let result = match command {
        args::Command::Validate { experiment, runtime } => cmd_validate(&experiment, runtime),
        args::Command::Run {
            corpus: Some(_), ..
        } => Err("--corpus is unavailable in this release".into()),
        args::Command::Run { experiment, .. } => cmd_run(&experiment),
        args::Command::Replay { experiment, case } => cmd_replay(&experiment, &case),
    };
    match result {
        Ok(exit) => exit.into(),
        Err(error) => {
            eprintln!("error: {error}");
            Exit::Usage.into()
        }
    }
}

fn load_configuration(path: &Path) -> Result<config::ResolvedExperiment, String> {
    let configuration = config::load_resolved(path).map_err(|error| error.to_string())?;
    for warning in &configuration.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(configuration)
}

fn cmd_validate(path: &Path, runtime: bool) -> Result<Exit, String> {
    let configuration = load_configuration(path)?;
    if runtime {
        prepare_runtime(&configuration)?;
    } else {
        WorkflowRunner::check_capabilities(&configuration.experiment)
            .map_err(|error| error.to_string())?;
    }
    eprintln!(
        "experiment '{}' is valid ({} steps)",
        configuration.experiment.name,
        configuration.experiment.steps.len()
    );
    Ok(Exit::Success)
}

fn prepare_runtime(
    configuration: &config::ResolvedExperiment,
) -> Result<(WorkflowRunner, Option<PreparedTarget>), String> {
    let runner = WorkflowRunner::from_resolved(configuration).map_err(|error| error.to_string())?;
    let target = PreparedTarget::for_experiment(&configuration.experiment, &configuration.directory)
        .map_err(|error| error.to_string())?;
    for name in runner.short_hidden() {
        eprintln!(
            "warning: hidden variable '{name}' has fewer than {} characters and is not hidden",
            crate::inspect::MIN_HIDDEN_LEN
        );
    }
    Ok((runner, target))
}

fn cmd_run(path: &Path) -> Result<Exit, String> {
    let configuration = load_configuration(path)?;
    let (mut runner, target) = prepare_runtime(&configuration)?;
    target::process::enable_terminal_cleanup()?;
    let destination = storage::RunDirectory::reserve(&configuration.directory)
        .map_err(|error| error.to_string())?;
    let max_cases = configuration.experiment.max_cases.get();
    let mut budget = match configuration.experiment.exploration.strategy {
        ExplorationStrategy::Enumerate => RunBudget::new(max_cases, None, None),
        ExplorationStrategy::Fuzz {
            max_execs,
            duration_s,
            ..
        } => RunBudget::new(
            max_cases,
            Some(max_execs),
            Some(Duration::from_secs(u64::from(duration_s))),
        ),
    };
    let target = start_target(target, &mut runner, budget.deadline())?;
    let progress = Rc::new(RefCell::new(progress::ProgressDisplay::new()));
    eprintln!("Endpoints: {}", runner.endpoint_count());
    let templates = runner.request_templates();
    if !templates.is_empty() {
        let mut display = progress.borrow_mut();
        if display.interactive() {
            let width = display.size().0;
            display.set_print(debugger::template_rows(&templates, width, runner.hidden_values()));
        } else {
            eprintln!("{}", debugger::template_rows(&templates, 100, runner.hidden_values()).join("\n"));
        }
    }
    let mut keys = None;
    if configuration.experiment.steps.iter().any(|step| step.debug.is_some()) {
        keys = debugger::Keys::start(&progress.borrow());
        let signals = keys.as_ref().map(debugger::Keys::signals);
        runner.set_inspector(Some(Box::new(debugger::Debugger::new(progress.clone(), signals))));
    }
    let secrets = runner.hidden_values().to_vec();
    let mut incidents = incidents::IncidentRecorder::default();
    let mut on_case_evidence = |case: &crate::evaluation::case::EvaluatedCase, number, oracle_evidence| {
        incidents.record_case(&configuration, case, number, &secrets, oracle_evidence, |kind, row| {
            progress.borrow_mut().add_evidence(kind, row);
        });
    };
    progress.borrow_mut().start_clock(budget.started_at());
    let result = exploration::enumerate::run_with_progress(
        &mut runner,
        &configuration.experiment,
        &mut budget,
        &mut |snapshot| progress.borrow_mut().update(snapshot),
        &mut on_case_evidence,
    );
    let elapsed = budget.elapsed();
    runner.set_inspector(None);
    drop(keys);
    let mut progress = progress.borrow_mut();
    progress.clear();
    finish_target(target, Duration::ZERO, budget.deadline());
    let result = result.map_err(|error| match error {
        crate::execution::runner::RunError::StoppedByUser => {
            "stopped by the user before the baseline was sent; nothing was recorded".to_owned()
        }
        error => format!("could not execute the regression workflow: {error}"),
    })?;
    let written = destination
        .write(&configuration, &result, runner.hidden_values(), incidents.transport_errors(), elapsed)
        .map_err(|error| error.to_string())?;
    let sections = progress.final_sections();
    let duration = progress::ProgressDisplay::final_duration(elapsed);
    reporting::print_regression_run(
        path, &result, &written, &progress.cases_line(written.record.counters.cases_executed),
        Some(&duration), &sections,
    );
    Ok(regression_exit(result.status()))
}

fn crash_label(record: &crate::artifacts::CaseRecord) -> String {
    let envar = record.regression_plan.as_ref().and_then(|plan| plan.envar.as_ref());
    if let Some(crate::artifacts::EnvarRef { step_id, variable, case }) = envar {
        let change = match case {
            crate::artifacts::EnvarCase::Spec(name) => Some(format!("{variable}={name}")),
            crate::artifacts::EnvarCase::Unset => Some(format!("{variable} unset")),
            crate::artifacts::EnvarCase::Flips { count, repeat } => {
                Some(format!("{variable}={}", crate::mutation::text::sweep_case_name(*count, *repeat)))
            }
            _ => None,
        };
        let rules = [crate::evaluation::case::STARTUP_REFUSES_RULE, crate::evaluation::case::STARTUP_DEFAULTS_RULE];
        let failed = record
            .step_results
            .iter()
            .flat_map(|step| &step.oracle_verdicts)
            .find(|check| rules.contains(&check.oracle_id.as_str()) && check.verdict == "fail");
        if let (Some(change), Some(check)) = (change, failed) {
            let observed = check.observed.as_deref().unwrap_or_default().trim_matches('"');
            return format!("{} · {step_id} · {change} · {observed}", check.oracle_id);
        }
    }
    if let Some(envfile) = record.regression_plan.as_ref().and_then(|plan| plan.envfile.as_ref()) {
        let observed = record
            .step_results
            .iter()
            .flat_map(|step| &step.oracle_verdicts)
            .find(|check| check.oracle_id == crate::evaluation::case::ENVFILE_REFUSES_RULE && check.verdict == "fail")
            .and_then(|check| check.observed.as_deref())
            .map(|observed| observed.trim_matches('"').to_owned());
        if let Some(observed) = observed {
            return format!("envfile:refuses · {} · {} · {observed}", envfile.step_id, envfile.name);
        }
    }
    let file_rules = [
        crate::evaluation::case::FILE_HANDLED_RULE,
        crate::evaluation::case::FILE_REFUSES_RULE,
        crate::evaluation::case::FILE_EXPECT_RULE,
    ];
    let file_failure = record.step_results.iter().find_map(|step| {
        let check = step.oracle_verdicts.iter()
            .find(|check| file_rules.contains(&check.oracle_id.as_str()) && check.verdict == "fail")?;
        Some((step.step_id.as_str(), check.oracle_id.as_str(), check.observed.as_deref().unwrap_or("field absent").trim_matches('"').to_owned()))
    });
    if let (Some((step_id, rule, observed)), Some(plan)) = (file_failure, record.regression_plan.as_ref()) {
        let change = match (&plan.variant, &plan.fuzz) {
            (Some(variant), _) => format!(
                "{}={}",
                variant.selector.strip_prefix(crate::experiment::types::FILE_SELECTOR_PREFIX).unwrap_or(&variant.selector),
                variant.name()
            ),
            (None, Some(fuzz)) => match changes_summary(record) {
                Some(changes) => format!("random case (seed {}, iteration {}): {changes}", fuzz.seed, fuzz.iteration),
                None => format!("random case (seed {}, iteration {})", fuzz.seed, fuzz.iteration),
            },
            (None, None) => match &plan.body_flips {
                Some(flips) => format!("body {}", crate::mutation::text::sweep_case_name(flips.count, flips.repeat)),
                None => "file changed".into(),
            },
        };
        return format!("{rule} · {step_id} · {change} · {observed}");
    }
    let malform = record.regression_plan.as_ref().and_then(|plan| plan.malform.as_ref());
    if let Some(malform) = malform {
        let observed = record
            .step_results
            .iter()
            .flat_map(|step| &step.oracle_verdicts)
            .find(|check| check.oracle_id == crate::evaluation::case::WIRE_HANDLED_RULE && check.verdict == "fail")
            .and_then(|check| check.observed.as_deref())
            .map(|observed| observed.trim_matches('"').to_owned());
        if let Some(observed) = observed {
            return format!("wire:handled · {} · {} · {observed}", malform.step_id, malform.name);
        }
    }
    let failed = record.step_results.iter().find_map(|step| {
        let check = step.oracle_verdicts.iter().find(|check| check.verdict == "fail")?;
        Some((check.oracle_id.as_str(), step))
    });
    let changes = changes_summary(record).map(|changes| format!(" · {changes}")).unwrap_or_default();
    match failed {
        Some((rule, step)) => match step.status {
            Some(status) => format!("{rule} · {}{changes} · HTTP {status}", step.step_id),
            None => format!("{rule} · {}{changes}", step.step_id),
        },
        None => "failed rule".into(),
    }
}

const CRASH_CHANGES_CHARS: usize = 100;

fn changes_summary(record: &crate::artifacts::CaseRecord) -> Option<String> {
    if record.changes.is_empty() {
        return None;
    }
    let joined = record.changes.join("; ");
    if joined.chars().count() <= CRASH_CHANGES_CHARS {
        return Some(joined);
    }
    Some(format!("{}…", joined.chars().take(CRASH_CHANGES_CHARS).collect::<String>()))
}

fn cmd_replay(path: &Path, record: &Path) -> Result<Exit, String> {
    let configuration = load_configuration(path)?;
    let (mut runner, target) = prepare_runtime(&configuration)?;
    let replay_error = |error| format!("replay {}: {error}", record.display());
    let prepared =
        replay::prepare_replay(record, &configuration, &runner).map_err(replay_error)?;
    if prepared.envfile_base_unverified() {
        eprintln!("Original envfile base is unverified (version 7 record).");
    }
    target::process::enable_terminal_cleanup()?;
    let target = start_target(target, &mut runner, Deadline::default())?;
    let result = replay::execute_replay(prepared, &mut runner).map_err(replay_error)?;
    let lost_connection = result
        .case
        .execution
        .step_results
        .iter()
        .any(|step| matches!(step.outcome, StepOutcome::TransportError { .. }));
    let target_exited = finish_target(
        target,
        if lost_connection { TARGET_EXIT_GRACE } else { Duration::ZERO },
        Deadline::default(),
    );
    match result.contract {
        replay::ReplayContract::Legacy => {
            eprintln!("Original OpenAPI contract is unverified (version 1 record).")
        }
        replay::ReplayContract::Changed(files) => {
            eprintln!(
                "Replay used a changed OpenAPI contract: {}",
                files.join(", ")
            );
        }
        replay::ReplayContract::Matching => {}
    }
    let report = regression_record(
        runner.experiment(),
        &result.case,
        0,
        runner.hidden_values(),
    );
    reporting::print_replayed_case(&result.case, &report);
    if target_exited {
        return Ok(Exit::Fail);
    }
    Ok(regression_exit(RunStatus::for_case(&result.case)))
}

fn start_target(
    target: Option<PreparedTarget>,
    runner: &mut WorkflowRunner,
    deadline: Deadline,
) -> Result<Option<target::RunningTarget>, String> {
    let Some(target) = target else {
        return Ok(None);
    };
    let ready_url = target.ready_url();
    let running = target.start(runner.hidden_values().to_vec(), deadline).map_err(|error| error.to_string())?;
    eprintln!(
        "Target ready: pid {} at {}",
        running.pid().unwrap_or_default(),
        ready_url
    );
    runner.set_monitor(Some(running.monitor()));
    Ok(Some(running))
}

const TARGET_EXIT_GRACE: Duration = Duration::from_millis(500);

fn finish_target(target: Option<target::RunningTarget>, grace: Duration, deadline: Deadline) -> bool {
    let Some(target) = target else {
        return false;
    };
    let (report, stopped) = target.finish_before(grace, deadline);
    if let Err(error) = stopped {
        eprintln!("warning: could not stop the target process: {error}");
    }
    match report {
        Some(report) => {
            eprintln!("{report}");
            true
        }
        None => false,
    }
}

fn regression_exit(status: RunStatus) -> Exit {
    match status {
        RunStatus::Passed => Exit::Success,
        RunStatus::Failed => Exit::Fail,
        RunStatus::Incomplete => Exit::Usage,
    }
}
