use std::collections::HashMap;
use std::time::Duration;

use crate::evaluation::case::{EvaluatedCase, ExecutedPlan};
use crate::execution::runner::{RunError, WorkflowRunner};
use crate::experiment::types::Experiment;
use crate::exploration::budget::{RunBudget, RunStopReason};
use crate::exploration::enumerate::{collect_findings, record_process_exit, report_case, unless_stopped};
use crate::finding::DedupMap;
use crate::experiment::types::ExplorationStrategy;
use crate::mutation::fuzz::{generate_case_with, GeneratorVersion};

const MAX_KEPT_CASES: usize = 200;
const KEPT_PER_RULE: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzSummary {
    pub seed: u64,
    pub executed: u64,
    pub kept: usize,
    pub incomplete: u64,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_random_phase(
    runner: &mut WorkflowRunner,
    experiment: &Experiment,
    budget: &mut RunBudget,
    seed: u64,
    findings: &mut DedupMap,
    cases: &mut Vec<EvaluatedCase>,
    on_progress: &mut impl FnMut(&FuzzSummary, usize),
    on_case_evidence: &mut impl FnMut(&EvaluatedCase, u32, bool),
) -> Result<(Option<RunStopReason>, FuzzSummary), RunError> {
    let mut summary = FuzzSummary {
        seed,
        executed: 0,
        kept: 0,
        incomplete: 0,
    };
    on_progress(&summary, findings.len());
    let max_fields = match experiment.exploration.strategy {
        ExplorationStrategy::Fuzz { max_fields, .. } => max_fields,
        ExplorationStrategy::Enumerate => None,
    };
    let mut kept_per_rule: HashMap<(String, String, String), u32> = HashMap::new();

    loop {
        if budget.remaining_time() == Some(Duration::ZERO) {
            return Ok((Some(RunStopReason::DeadlineExpired), summary));
        }
        if budget.execs_exhausted() {
            return Ok((Some(RunStopReason::MaxExecsReached), summary));
        }
        let Some(case) = generate_case_with(
            experiment, |step, selector| runner.baseline_value(step, selector), seed, summary.executed,
            GeneratorVersion::CURRENT, max_fields,
        )
        else {
            return Ok((None, summary));
        };
        if budget.deadline().expired() {
            return Ok((Some(RunStopReason::DeadlineExpired), summary));
        }
        let Some(execution) = unless_stopped(runner.execute_fuzz_case(&case))? else {
            return Ok((Some(RunStopReason::StoppedByUser), summary));
        };
        budget.record_request();
        let key_expectation = case.key_rename.as_ref().and_then(|rename| rename.expectation());
        let json_example = case.key_rename.as_ref().map(|rename| rename.action.clone());
        let mut evaluated = EvaluatedCase::new(
            experiment,
            execution,
            ExecutedPlan::Fuzz {
                step_id: case.step_id,
                replacements: case.replacements,
                seed,
                iteration: summary.executed,
                generator: GeneratorVersion::CURRENT.number(),
                max_fields,
                key_expectation,
                json_example,
            },
            &runner.schema_cache,
        );
        evaluated.changes = runner.describe_changes(&evaluated.plan);
        summary.executed += 1;
        collect_findings(findings, &evaluated, runner);

        if let Some(diagnostic) = record_process_exit(findings, &evaluated, runner, budget.deadline()) {
            evaluated.process_exit = Some(diagnostic);
            summary.kept += 1;
            report_case(on_case_evidence, &evaluated, cases.len() as u32 + 1, true);
            cases.push(evaluated);
            on_progress(&summary, findings.len());
            return Ok((Some(RunStopReason::ProcessExit), summary));
        }
        if evaluated.deadline_expired() {
            summary.incomplete += 1;
            summary.kept += 1;
            report_case(on_case_evidence, &evaluated, cases.len() as u32 + 1, true);
            cases.push(evaluated);
            on_progress(&summary, findings.len());
            return Ok((Some(RunStopReason::DeadlineExpired), summary));
        }

        let rules: Vec<(String, String, String)> = evaluated
            .failures()
            .map(|(step, check, category)| {
                (
                    evaluated.execution.step_results[step].step_id.clone(),
                    evaluated.checks[step][check].oracle.id.clone(),
                    format!("{category:?}"),
                )
            })
            .collect();
        if rules.is_empty() {
            report_case(on_case_evidence, &evaluated, cases.len() as u32 + 1, false);
            if evaluated.is_incomplete() {
                summary.incomplete += 1;
            }
            on_progress(&summary, findings.len());
            continue;
        }
        let new_evidence = rules
            .iter()
            .any(|rule| kept_per_rule.get(rule).copied().unwrap_or(0) < KEPT_PER_RULE);
        let retain = new_evidence && summary.kept < MAX_KEPT_CASES;
        report_case(on_case_evidence, &evaluated, cases.len() as u32 + 1, retain);
        if retain {
            for rule in rules {
                *kept_per_rule.entry(rule).or_default() += 1;
            }
            summary.kept += 1;
            cases.push(evaluated);
        }
        on_progress(&summary, findings.len());
    }
}

pub(crate) fn random_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    (nanos ^ (u64::from(std::process::id()) << 32)).max(1)
}
