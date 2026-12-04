use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

use crate::evaluation::case::{EvaluatedCase, ExecutedPlan};
use crate::execution::runner::{RunError, WorkflowRunner};
use crate::experiment::types::Experiment;
use crate::exploration::budget::{RunBudget, RunStopReason};
use crate::exploration::enumerate::{collect_findings, record_process_exit, report_case};
use crate::finding::DedupMap;
use crate::experiment::types::ExplorationStrategy;
use crate::mutation::fuzz::{derive_from_corpus, generate_case_with, GeneratorVersion};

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

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FuzzSummary {
    pub seed: u64,
    pub executed: u64,
    pub kept: usize,
    pub incomplete: u64,
    pub responses: BTreeMap<String, BTreeMap<String, u64>>,
    pub mutated_steps: BTreeSet<String>,
    pub expected_refusals: BTreeMap<String, u64>,
    pub signatures: usize,
    pub corpus: usize,
    pub derived: u64,
    pub unsaved_signatures: u64,
}

impl FuzzSummary {
    fn count_responses(&mut self, case: &EvaluatedCase) {
        for (index, step) in case.execution.step_results.iter().enumerate() {
            let refused = step.observation.as_ref().and_then(crate::observation::StepObservation::status)
                .is_some_and(|status| (400..500).contains(&status));
            if refused && case.checks.get(index).is_some_and(|checks| checks.iter().any(|check| check.confirms_http_refusal())) {
                *self.expected_refusals.entry(step.step_id.clone()).or_default() += 1;
            }
            let counts = self.responses.entry(step.step_id.clone()).or_default();
            if step.copies.is_empty() {
                *counts.entry(response_label(&step.outcome, step.observation.as_ref())).or_default() += 1;
            }
            for copy in &step.copies {
                *counts.entry(response_label(&copy.outcome, copy.observation.as_ref())).or_default() += 1;
            }
        }
    }

    pub(crate) fn rarely_accepted(&self) -> Vec<(&str, u64)> {
        self.mutated_steps
            .iter()
            .filter_map(|step| {
                let counts = self.responses.get(step)?;
                let answered: u64 = counts.iter().filter(|(label, _)| label.parse::<u16>().is_ok()).map(|(_, count)| count).sum();
                let accepted: u64 = counts.iter().filter(|(label, _)| label.starts_with('2')).map(|(_, count)| count).sum();
                let expected = self.expected_refusals.get(step).copied().unwrap_or(0);
                let total: u64 = counts.values().sum();
                let useful = (accepted + expected) * 100 / total.max(1);
                (answered > 0 && total >= RARELY_ACCEPTED_MIN_CASES && useful < RARELY_ACCEPTED_PERCENT)
                    .then_some((step.as_str(), accepted * 100 / total.max(1)))
            })
            .collect()
    }
}

const RARELY_ACCEPTED_MIN_CASES: u64 = 50;
const RARELY_ACCEPTED_PERCENT: u64 = 5;

fn response_label(outcome: &crate::execution::runner::StepOutcome, observation: Option<&crate::observation::StepObservation>) -> String {
    observation
        .and_then(crate::observation::StepObservation::response_label)
        .unwrap_or_else(|| crate::exploration::signature::outcome_kind(outcome).to_owned())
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
    let mut summary = FuzzSummary { seed, ..FuzzSummary::default() };
    let mut corpus = crate::exploration::corpus::Corpus::default();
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
        let derived = (summary.executed % 2 == 1).then(|| derive_from_corpus(
            experiment, |step, selector| runner.baseline_value(step, selector), corpus.entries(), seed, summary.executed,
            max_fields,
        )).flatten();
        let (case, generator) = match derived {
            Some(case) => (case, GeneratorVersion::Derived),
            None => match generate_case_with(
                experiment, |step, selector| runner.baseline_value(step, selector), seed, summary.executed,
                GeneratorVersion::CURRENT, max_fields,
            ) {
                Some(case) => (case, GeneratorVersion::CURRENT),
                None => return Ok((None, summary)),
            },
        };
        let explored = case.clone();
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
                origins: case.origins,
                seed,
                iteration: summary.executed,
                generator: generator.number(),
                max_fields,
                key_expectation,
                json_example,
            },
            &runner.schema_cache,
        );
        evaluated.changes = runner.describe_changes(&evaluated.plan);
        summary.executed += 1;
        summary.derived += u64::from(generator == GeneratorVersion::Derived);
        summary.mutated_steps.insert(explored.step_id.clone());
        summary.count_responses(&evaluated);
        corpus.observe(crate::exploration::signature::case_signature(&evaluated), &explored);
        summary.signatures = corpus.signatures();
        summary.corpus = corpus.entries().len();
        summary.unsaved_signatures = corpus.unsaved();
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
