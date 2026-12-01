use crate::evaluation::case::{EvaluatedCase, ExecutedPlan, RunStatus};
use std::time::{Duration, Instant};

use crate::execution::runner::{ExecutionTotals, RunError, WorkflowRunner};
use crate::execution::deadline::Deadline;
use crate::experiment::types::{Experiment, ExplorationStrategy};
use crate::exploration::fuzz::{random_seed, run_random_phase, FuzzSummary};
use crate::exploration::RunProgress;
use crate::exploration::budget::{RunBudget, RunStopReason};
use crate::finding::{DedupMap, FindingKind, FindingOccurrence, GroupingKey};
use crate::mutation::build_descriptors;
use crate::target::ProcessStatus;

mod plan;

pub(crate) use plan::envar_enumerated_cases;
use plan::DeterministicPlan;

pub struct EnumerationResult {
    pub totals: ExecutionTotals,
    pub baseline_case: EvaluatedCase,
    pub cases: Vec<EvaluatedCase>,
    pub discards: Vec<DiscardRecord>,
    pub findings: DedupMap,
    pub stop_reason: RunStopReason,
    pub phase_completed: bool,
    pub fuzz: Option<FuzzSummary>,
    pub planned_cases: usize,
    pub capped_by_max_cases: bool,
}

#[derive(Debug, Clone)]
pub struct DiscardRecord {
    pub reason: DiscardReason,
    pub plan_index: usize,
}

#[derive(Debug, Clone)]
pub enum DiscardReason {
    Encoding(String),
    Duplicate,
}

impl EnumerationResult {
    pub(crate) fn saved_cases(&self) -> impl Iterator<Item = &EvaluatedCase> {
        std::iter::once(&self.baseline_case)
            .filter(|case| case.execution.was_executed)
            .chain(&self.cases)
    }

    pub(crate) fn status(&self) -> RunStatus {
        if !self.baseline_case.execution.was_executed {
            return RunStatus::Incomplete;
        }
        if self.stop_reason == RunStopReason::ProcessExit {
            return RunStatus::Failed;
        }
        RunStatus::classify(
            self.baseline_case.setup_failure().is_some(),
            !self.findings.is_empty(),
            !matches!(
                self.stop_reason,
                RunStopReason::EnumerationComplete
                    | RunStopReason::MaxCasesReached
                    | RunStopReason::DeadlineExpired
                    | RunStopReason::MaxExecsReached
                    | RunStopReason::StoppedByUser
            ) || self.baseline_case.is_incomplete()
                || self.cases.iter().any(EvaluatedCase::is_incomplete)
                || self.fuzz.as_ref().is_some_and(|summary| summary.incomplete > 0),
        )
    }

    pub(crate) fn record_late_exit(
        &mut self,
        case_id: &str,
        diagnostic: crate::artifacts::ProcessExitDiagnostic,
        at_shutdown: bool,
    ) -> Option<(&EvaluatedCase, u32)> {
        let saved = if self.baseline_case.execution.case_id == case_id {
            Some((&mut self.baseline_case, 0))
        } else {
            self.cases.iter_mut().enumerate()
                .find(|(_, case)| case.execution.case_id == case_id)
                .map(|(index, case)| (case, index as u32 + 1))
        };
        if saved.as_ref().is_some_and(|(case, _)| case.process_exit.is_some()) {
            return None;
        }
        if at_shutdown {
            self.stop_reason = RunStopReason::ProcessExit;
            self.phase_completed = false;
        }
        insert_process_exit(&mut self.findings, case_id, &diagnostic);
        saved.map(|(case, number)| {
            case.process_exit = Some(diagnostic);
            (&*case, number)
        })
    }
}

pub fn run_enumeration(
    runner: &mut WorkflowRunner,
    experiment: &Experiment,
    budget: &mut RunBudget,
) -> Result<EnumerationResult, RunError> {
    run_with_progress(runner, experiment, budget, &mut |_| {}, &mut |_, _, _| {})
}

pub(crate) fn run_with_progress(
    runner: &mut WorkflowRunner,
    experiment: &Experiment,
    budget: &mut RunBudget,
    on_progress: &mut impl FnMut(&RunProgress),
    on_case_evidence: &mut impl FnMut(&EvaluatedCase, u32, bool),
) -> Result<EnumerationResult, RunError> {
    runner.with_run(budget.deadline(), |runner| {
        run_with_budget(runner, experiment, budget, on_progress, on_case_evidence)
    })
}

fn run_with_budget(
    runner: &mut WorkflowRunner,
    experiment: &Experiment,
    budget: &mut RunBudget,
    on_progress: &mut impl FnMut(&RunProgress),
    on_case_evidence: &mut impl FnMut(&EvaluatedCase, u32, bool),
) -> Result<EnumerationResult, RunError> {
    let mut progress = RunProgress::default();
    on_progress(&progress);
    if budget.deadline().expired() {
        budget.stop(RunStopReason::DeadlineExpired);
        return Err(RunError::DeadlineExpired);
    }
    let baseline = runner.execute_baseline_for_run()?;
    if !baseline.was_executed && baseline.requests_sent == 0 {
        return Err(RunError::StoppedByUser);
    }
    let mut baseline = EvaluatedCase::new(experiment, baseline, ExecutedPlan::Baseline, &runner.schema_cache);
    let mut findings = DedupMap::new();
    let baseline_stop = if !baseline.execution.was_executed {
        Some(RunStopReason::StoppedByUser)
    } else {
        budget.record_case();
        let setup_failed = baseline.setup_failure().is_some();
        if !setup_failed {
            collect_findings(&mut findings, &baseline, runner);
        }
        baseline.process_exit = record_process_exit(&mut findings, &baseline, runner, budget.deadline());
        report_case(on_case_evidence, &baseline, 0, true);
        progress.deterministic_completed = budget.cases_executed();
        progress.findings = findings.len();
        on_progress(&progress);
        if baseline.process_exit.is_some() {
            Some(RunStopReason::ProcessExit)
        } else if setup_failed {
            Some(RunStopReason::SetupCheckFailed)
        } else if baseline.deadline_expired() {
            Some(RunStopReason::DeadlineExpired)
        } else if baseline.is_incomplete() {
            Some(RunStopReason::BaselineIncomplete)
        } else {
            None
        }
    };
    if let Some(stop_reason) = baseline_stop {
        budget.stop(stop_reason.clone());
        return Ok(EnumerationResult {
            totals: runner.totals(),
            baseline_case: baseline,
            cases: Vec::new(),
            discards: Vec::new(),
            findings,
            stop_reason,
            phase_completed: false,
            fuzz: None,
            planned_cases: 0,
            capped_by_max_cases: false,
        });
    }

    let available_slots = usize::from(experiment.max_cases.get()).saturating_sub(1);
    let plan = DeterministicPlan::new(experiment, available_slots, |step, selector| {
        runner.baseline_value(step, selector)
    });
    let planned_cases = plan.planned_count();
    let selected_sequence_stop = if plan.variants_exceed_slots(available_slots) {
        RunStopReason::MaxCasesReached
    } else {
        RunStopReason::EnumerationComplete
    };

    if let ExplorationStrategy::Fuzz { max_execs, .. } = experiment.exploration.strategy {
        if !build_descriptors(experiment).is_empty()
            || experiment.steps.iter().any(|step| !step.key_mutators.is_empty())
            || experiment.steps.iter().flat_map(|step| &step.mutators)
                .any(|mutator| matches!(mutator, crate::experiment::types::MutatorDecl::Body { .. }))
        {
            progress.random_limit = Some(max_execs);
        }
    }
    progress.enumeration_planned = planned_cases;
    progress.enumeration_slots = available_slots;
    progress.total_limit = Some(
        1 + planned_cases.min(available_slots) as u64 + u64::from(progress.random_limit.unwrap_or(0)),
    );
    on_progress(&progress);

    let mut cases = Vec::new();
    let mut interruption = None;
    for planned in plan.into_cases() {
        if !budget.can_start_case() {
            interruption = Some(if budget.remaining_time() == Some(Duration::ZERO) {
                RunStopReason::DeadlineExpired
            } else {
                budget.stop_reason.clone().unwrap_or(RunStopReason::MaxCasesReached)
            });
            break;
        }

        let mut case = match planned.execute(runner, experiment) {
            Ok(case) => case,
            Err(RunError::StoppedByUser) => {
                budget.stop(RunStopReason::StoppedByUser);
                interruption = Some(RunStopReason::StoppedByUser);
                break;
            }
            Err(RunError::TargetRestart) => {
                budget.stop(RunStopReason::TargetRestartFailed);
                interruption = Some(RunStopReason::TargetRestartFailed);
                break;
            }
            Err(error) => return Err(error),
        };
        budget.record_case();
        collect_findings(&mut findings, &case, runner);
        case.process_exit = record_process_exit(&mut findings, &case, runner, budget.deadline());
        let exited = case.process_exit.is_some();
        let deadline_expired = case.deadline_expired();
        report_case(on_case_evidence, &case, cases.len() as u32 + 1, true);
        progress.deterministic_completed = budget.cases_executed();
        progress.findings = findings.len();
        on_progress(&progress);
        cases.push(case);

        if exited && !runner.restarts_target_each_case() {
            budget.stop(RunStopReason::ProcessExit);
            interruption = Some(RunStopReason::ProcessExit);
            break;
        }
        if deadline_expired {
            budget.stop(RunStopReason::DeadlineExpired);
            interruption = Some(RunStopReason::DeadlineExpired);
            break;
        }
    }
    let phase_completed = interruption.is_none();
    let mut stop_reason = interruption.unwrap_or(selected_sequence_stop);

    let capped_by_max_cases = matches!(stop_reason, RunStopReason::MaxCasesReached);
    let mut fuzz = None;
    if let ExplorationStrategy::Fuzz { seed, .. } = &experiment.exploration.strategy {
        if matches!(
            stop_reason,
            RunStopReason::EnumerationComplete | RunStopReason::MaxCasesReached
        ) {
            let seed = seed.unwrap_or_else(random_seed);
            let (random_stop, summary) = run_random_phase(
                runner,
                experiment,
                budget,
                seed,
                &mut findings,
                &mut cases,
                &mut |random, findings_count| {
                    if progress.random_limit.is_some() {
                        progress.random = Some(random.clone());
                        progress.findings = findings_count;
                        on_progress(&progress);
                    }
                },
                on_case_evidence,
            )?;
            if let Some(random_stop) = random_stop {
                stop_reason = random_stop;
            }
            fuzz = Some(summary);
        }
    }

    if stop_reason == RunStopReason::DeadlineExpired {
        budget.stop(RunStopReason::DeadlineExpired);
    }

    Ok(EnumerationResult {
        totals: runner.totals(),
        baseline_case: baseline,
        cases,
        discards: Vec::new(),
        findings,
        stop_reason,
        phase_completed,
        fuzz,
        planned_cases,
        capped_by_max_cases,
    })
}

pub(crate) fn report_case(
    on_case_evidence: &mut impl FnMut(&EvaluatedCase, u32, bool),
    case: &EvaluatedCase,
    number: u32,
    keep_oracle_evidence: bool,
) {
    let oracle_evidence = keep_oracle_evidence && case.failures().next().is_some();
    if oracle_evidence || crate::execution::diagnostic::for_case(case).next().is_some() {
        on_case_evidence(case, number, oracle_evidence);
    }
}

const PROCESS_EXIT_GRACE: Duration = Duration::from_millis(500);

pub(crate) fn record_process_exit(
    findings: &mut DedupMap,
    case: &EvaluatedCase,
    runner: &mut WorkflowRunner,
    run_deadline: Deadline,
) -> Option<crate::artifacts::ProcessExitDiagnostic> {
    let failed_step = case
        .execution
        .step_results
        .iter()
        .find(|step| crate::execution::diagnostic::transport_failure(&step.outcome).is_some());
    let (deadline, _) = run_deadline.limit(PROCESS_EXIT_GRACE);
    let (exit_code, signal) = loop {
        match runner.process_status() {
            Some(ProcessStatus::Exited { code, signal }) => break (code, signal),
            Some(ProcessStatus::Running) if failed_step.is_some() && Instant::now() < deadline => {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(20)));
            }
            _ => return None,
        }
    };
    let step_id = failed_step.map(|step| step.step_id.as_str())
        .or_else(|| case.execution.last_observed_step())?;
    let diagnostic = crate::artifacts::ProcessExitDiagnostic {
        step_id: step_id.to_owned(),
        exit_code,
        signal,
    };
    insert_process_exit(findings, &case.execution.case_id, &diagnostic);
    if runner.last_case.as_ref().is_some_and(|location| location.case_id == case.execution.case_id) {
        runner.last_case = None;
    }
    Some(diagnostic)
}

fn insert_process_exit(
    findings: &mut DedupMap,
    case_id: &str,
    diagnostic: &crate::artifacts::ProcessExitDiagnostic,
) {
    findings.insert(
        GroupingKey::ProcessExit {
            build_fingerprint: [0; 32],
            exit_code: diagnostic.exit_code,
            signal: diagnostic.signal,
        },
        FindingOccurrence {
            case_id: case_id.to_owned(),
            step_id: diagnostic.step_id.clone(),
            oracle_id: None,
            verdict: None,
        },
        None,
        None,
    );
}

pub(crate) fn collect_findings(findings: &mut DedupMap, case: &EvaluatedCase, runner: &WorkflowRunner) {
    for (step, check, category) in case.failures() {
        let step_id = &case.execution.step_results[step].step_id;
        let check = &case.checks[step][check];
        let contract_fingerprint = runner.contract_fingerprint(step_id).unwrap_or([0; 32]);
        findings.insert(
            GroupingKey::OracleFailure {
                contract_fingerprint,
                kind: FindingKind::OracleFailure,
                step_id: step_id.clone(),
                oracle_id: check.oracle.id.clone(),
                violation_category: format!("{category:?}"),
            },
            FindingOccurrence {
                case_id: case.execution.case_id.clone(),
                step_id: step_id.clone(),
                oracle_id: Some(check.oracle.id.clone()),
                verdict: Some(check.evaluation.verdict.clone()),
            },
            None,
            None,
        );
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_baseline_writes_totals_without_case_evidence() {
        use crate::experiment::types::Step;
        use crate::inspect::{Control, RequestInspector, RequestView, ResponseView};
        use crate::storage::RunDirectory;

        struct StopAfter(usize);
        impl RequestInspector for StopAfter {
            fn before_send(&mut self, _: &Step, _: &RequestView, _: &[String]) -> Control {
                if self.0 == 0 {
                    Control::Stop
                } else {
                    self.0 -= 1;
                    Control::Send
                }
            }

            fn after_send(&mut self, _: &Step, _: &ResponseView, _: &[String]) {}
        }

        let dir = std::env::temp_dir().join(format!("nadir-baseline-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("experiment.yaml");
        std::fs::write(&path, r#"
version: 1
experiment:
  name: baseline
  max_cases: 1
  protocols: {}
  steps:
    - {id: first, protocol: cli, command: [/bin/true], debug: true}
    - {id: second, protocol: cli, command: [/bin/true], debug: true}
"#).unwrap();
        let configuration = crate::config::load_resolved(&path).unwrap();
        let mut runner = WorkflowRunner::from_resolved(&configuration).unwrap();
        runner.set_inspector(Some(Box::new(StopAfter(0))));
        let result = run_enumeration(&mut runner, &configuration.experiment, &mut RunBudget::new(1, None, None));
        assert!(matches!(result, Err(RunError::StoppedByUser)));

        runner.set_inspector(Some(Box::new(StopAfter(1))));
        let result = run_enumeration(&mut runner, &configuration.experiment, &mut RunBudget::new(1, None, None)).unwrap();
        let written = RunDirectory::reserve(&dir).unwrap()
            .write(&configuration, &result, &[], 0, Duration::ZERO).unwrap();
        assert_eq!(result.stop_reason, RunStopReason::StoppedByUser);
        assert_eq!(written.record.status, Some(RunStatus::Incomplete));
        assert_eq!(written.record.counters.cases_executed, 1);
        assert_eq!(written.record.counters.requests_sent, 1);
        assert_eq!(written.record.counters.cases_saved, Some(0));
        assert!(written.record.baseline_case.is_none());
        assert!(written.run_file.is_file());
        assert!(written.case_path(0).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expiry_between_cases_preserves_the_completed_baseline() {
        let path = std::env::temp_dir().join(format!("nadir-budget-{}.yaml", uuid::Uuid::new_v4()));
        std::fs::write(&path, r#"
version: 1
experiment:
  name: deadline
  max_cases: 2
  protocols: {}
  steps:
    - id: command
      protocol: cli
      command: [/bin/true]
      env: {TEST: base}
      cases:
        mutators:
          - {use: envar, variables: [TEST], values: [next]}
"#).unwrap();
        let configuration = crate::config::load_resolved(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let mut runner = WorkflowRunner::from_resolved(&configuration).unwrap();
        let duration = Duration::from_millis(250);
        let mut budget = RunBudget::new(2, None, Some(duration));
        let mut paused = false;
        let result = run_with_progress(
            &mut runner, &configuration.experiment, &mut budget,
            &mut |progress| {
                if progress.deterministic_completed == 1 && !paused {
                    paused = true;
                    std::thread::sleep(duration);
                }
            },
            &mut |_, _, _| {},
        ).unwrap();
        assert_eq!(result.stop_reason, RunStopReason::DeadlineExpired);
        assert_eq!(result.status(), RunStatus::Passed);
        assert!(result.cases.is_empty());
        assert_eq!(budget.cases_executed(), 1);
    }
}
