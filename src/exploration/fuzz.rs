use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::evaluation::case::{EvaluatedCase, ExecutedPlan};
use crate::execution::runner::{RunError, WorkflowRunner};
use crate::experiment::types::Experiment;
use crate::exploration::budget::{RunBudget, RunStopReason};
use crate::exploration::enumerate::{collect_findings, record_process_exit, report_case};
use crate::finding::DedupMap;
use crate::experiment::types::ExplorationStrategy;
use crate::mutation::fuzz::{generate_case_with, GeneratorVersion};

const MAX_KEPT_CASES: usize = 200;
const KEPT_PER_RULE: u32 = 5;

#[derive(Default)]
struct Retention {
    kept: usize,
    per_rule: HashMap<(String, String, String), u32>,
    exits: HashSet<(Option<i32>, Option<i32>)>,
}

impl Retention {
    fn admits(
        &mut self,
        process_exit: Option<&crate::artifacts::ProcessExitDiagnostic>,
        deadline_expired: bool,
        rules: Vec<(String, String, String)>,
    ) -> bool {
        let admitted = match process_exit {
            Some(exit) => self.exits.insert((exit.exit_code, exit.signal)),
            None if self.kept >= MAX_KEPT_CASES => false,
            None if deadline_expired => true,
            None => {
                let sampled = rules.iter().any(|rule| self.per_rule.get(rule).copied().unwrap_or(0) < KEPT_PER_RULE);
                if sampled {
                    for rule in rules {
                        *self.per_rule.entry(rule).or_default() += 1;
                    }
                }
                sampled
            }
        };
        self.kept += usize::from(admitted);
        admitted
    }
}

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
    let mut retention = Retention::default();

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
        let execution = match runner.execute_fuzz_case(&case) {
            Ok(execution) => execution,
            Err(RunError::StoppedByUser) => return Ok((Some(RunStopReason::StoppedByUser), summary)),
            Err(RunError::TargetRestart) => return Ok((Some(RunStopReason::TargetRestartFailed), summary)),
            Err(error) => return Err(error),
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

        evaluated.process_exit = record_process_exit(findings, &evaluated, runner, budget.deadline());
        let process_exited = evaluated.process_exit.is_some();
        let deadline_expired = !process_exited && evaluated.deadline_expired();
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
        if !process_exited && (deadline_expired || (rules.is_empty() && evaluated.is_incomplete())) {
            summary.incomplete += 1;
        }
        let retain = retention.admits(evaluated.process_exit.as_ref(), deadline_expired, rules);
        if retain || !process_exited {
            report_case(on_case_evidence, &evaluated, cases.len() as u32 + 1, retain);
        }
        if retain {
            summary.kept += 1;
            cases.push(evaluated);
        }
        on_progress(&summary, findings.len());
        if process_exited && !runner.restarts_target_each_case() {
            return Ok((Some(RunStopReason::ProcessExit), summary));
        }
        if deadline_expired {
            return Ok((Some(RunStopReason::DeadlineExpired), summary));
        }
    }
}

pub(crate) fn random_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    (nanos ^ (u64::from(std::process::id()) << 32)).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::ProcessExitDiagnostic;

    #[test]
    fn a_new_crash_signature_is_kept_even_after_the_case_cap() {
        let mut retention = Retention::default();
        let rule = |index: usize| vec![("step".to_owned(), format!("rule-{index}"), "Assertion".to_owned())];
        let kept = (0..MAX_KEPT_CASES / KEPT_PER_RULE as usize)
            .flat_map(|index| std::iter::repeat_n(index, KEPT_PER_RULE as usize))
            .filter(|index| retention.admits(None, false, rule(*index)))
            .count();
        assert_eq!(kept, MAX_KEPT_CASES);
        assert!(!retention.admits(None, false, rule(999)));
        assert!(!retention.admits(None, true, Vec::new()));
        let exit = |code| ProcessExitDiagnostic { step_id: "step".into(), exit_code: Some(code), signal: None };
        assert!(retention.admits(Some(&exit(7)), false, Vec::new()));
        assert!(!retention.admits(Some(&exit(7)), false, Vec::new()));
        assert!(retention.admits(Some(&exit(9)), false, Vec::new()));
    }

    #[test]
    fn each_rule_keeps_at_most_its_samples() {
        let mut retention = Retention::default();
        let rules = || vec![("step".to_owned(), "only".to_owned(), "Assertion".to_owned())];
        let kept = (0..20).filter(|_| retention.admits(None, false, rules())).count();
        assert_eq!(kept, KEPT_PER_RULE as usize);
    }
}
