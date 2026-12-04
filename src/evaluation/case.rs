use crate::adapters::cli::envbreak::CaseEvidence as EnvFileEvidence;
use crate::adapters::cli::checks as cli_checks;
use crate::adapters::http::checks as http_checks;
use crate::execution::runner::{CaseResult, StepOutcome};
use crate::experiment::selectors::ObservationSelector;
use crate::experiment::types::{
    ExpectCondition, Expected, Experiment, OracleDecl, OracleType, ReplacementValue,
};
use crate::mutation::RegressionVariant;
use crate::observation::StepObservation;

use crate::adapters::http::schema_validator::SchemaValidatorCache;

pub(crate) const SCHEMA_REJECTION_RULE: &str = "schema:rejects-invalid";
pub(crate) const WIRE_HANDLED_RULE: &str = "wire:handled";
pub(crate) const STARTUP_REFUSES_RULE: &str = "startup:refuses";
pub(crate) const STARTUP_DEFAULTS_RULE: &str = "startup:defaults";
pub(crate) const ENVFILE_REFUSES_RULE: &str = "envfile:refuses";
pub(crate) const BODY_HANDLED_RULE: &str = "body:handled";
pub(crate) const FILE_HANDLED_RULE: &str = "file:handled";
pub(crate) const FILE_REFUSES_RULE: &str = "file:refuses";
pub(crate) const FILE_EXPECT_RULE: &str = "file:expect";
pub(crate) const HTTP_REFUSES_RULE: &str = "http:refuses";
pub(crate) const HTTP_EXPECT_RULE: &str = "http:expect";

enum SpecJudgement<'a> {
    Refuses(&'a str, &'a str),
    Defaults(&'a str),
}

fn spec_rule<'a>(step: &'a crate::experiment::types::Step, variable: &str) -> Option<&'a crate::adapters::cli::spec::SpecRule> {
    use crate::experiment::types::{EnvarVariableRule, MutatorDecl};
    step.mutators.iter().find_map(|mutator| match mutator {
        MutatorDecl::Envar { variables, .. } => variables.iter().find_map(|candidate| match &candidate.rule {
            EnvarVariableRule::Spec(rule) if candidate.name == variable => Some(rule),
            _ => None,
        }),
        _ => None,
    })
}
use super::{evaluate_check, OracleContext, OracleEvaluation, Verdict};

pub struct EvaluatedCase {
    pub execution: CaseResult,
    pub plan: ExecutedPlan,
    pub(crate) checks: Vec<Vec<CaseCheck>>,
    pub process_exit: Option<crate::artifacts::ProcessExitDiagnostic>,
    pub changes: Vec<String>,
}

pub enum ExecutedPlan {
    Baseline,
    Corpus(crate::mutation::text::CorpusCaseRef),
    Variant {
        step_id: String,
        selector: String,
        replacement: ReplacementValue,
        replay: Option<RegressionVariant>,
    },
    Fuzz {
        step_id: String,
        replacements: Vec<(String, ReplacementValue)>,
        origins: Vec<Option<usize>>,
        seed: u64,
        iteration: u64,
        generator: u32,
        max_fields: Option<u16>,
        key_expectation: Option<(String, u16)>,
        json_example: Option<crate::experiment::types::JsonExample>,
    },
    Envar {
        step_id: String,
        variable: String,
        case: crate::artifacts::EnvarCase,
        value: Option<String>,
    },
    EnvFile {
        step_id: String,
        name: String,
        file: String,
        base_sha256: String,
    },
    Malform {
        step_id: String,
        malformation: crate::adapters::http_raw::Malformation,
    },
    BodyCase {
        step_id: String,
        case: crate::mutation::body::BodyCase,
    },
    Example {
        example_id: String,
        step_id: String,
        expect_status: u16,
        json_example: Option<crate::experiment::types::JsonExample>,
    },
}

pub(crate) struct CaseCheck {
    pub oracle: OracleDecl,
    pub evaluation: OracleEvaluation,
    pub record_observation_on_pass: bool,
}

impl CaseCheck {
    pub(crate) fn confirms_http_refusal(&self) -> bool {
        self.evaluation.verdict == Verdict::Pass
            && matches!(self.oracle.select, Some(ObservationSelector::Status))
            && matches!(self.oracle.expect, Some(
                ExpectCondition::ClientError | ExpectCondition::Rejected
                | ExpectCondition::Equals(_) | ExpectCondition::OneOf(_)
            ))
    }
}

fn usable_response(observation: &Option<StepObservation>) -> bool {
    observation.as_ref().is_some_and(StepObservation::is_usable)
}

impl EvaluatedCase {
    pub(crate) fn new(
        experiment: &Experiment,
        execution: CaseResult,
        plan: ExecutedPlan,
        schema_cache: &SchemaValidatorCache,
    ) -> Self {
        Self::evaluate(experiment, execution, plan, schema_cache, None)
    }

    pub(crate) fn new_envfile(
        experiment: &Experiment,
        execution: CaseResult,
        evidence: EnvFileEvidence<'_>,
        schema_cache: &SchemaValidatorCache,
    ) -> Self {
        let plan = ExecutedPlan::EnvFile {
            step_id: evidence.step_id.to_owned(),
            name: evidence.name.to_owned(),
            file: evidence.file.to_owned(),
            base_sha256: evidence.base_sha256.to_owned(),
        };
        Self::evaluate(experiment, execution, plan, schema_cache, Some(evidence))
    }

    fn evaluate(
        experiment: &Experiment,
        mut execution: CaseResult,
        plan: ExecutedPlan,
        schema_cache: &SchemaValidatorCache,
        envfile_evidence: Option<EnvFileEvidence<'_>>,
    ) -> Self {
        let outputs = std::collections::HashMap::new();
        let mut checks_by_step: Vec<Vec<CaseCheck>> = Vec::with_capacity(execution.step_results.len());
        for index in 0..execution.step_results.len() {
            if let StepOutcome::SkippedPendingRefusal { reason, producer_id } = &execution.step_results[index].outcome {
                let confirmed = execution.step_results[..index].iter().zip(&checks_by_step)
                    .find(|(step, _)| &step.step_id == producer_id)
                    .is_some_and(|(step, checks)| {
                        usable_response(&step.observation)
                            && checks.iter().any(CaseCheck::confirms_http_refusal)
                    });
                let reason = reason.clone();
                execution.step_results[index].outcome = if confirmed {
                    StepOutcome::SkippedAfterRefusal { reason }
                } else {
                    StepOutcome::Skipped { reason }
                };
            }
            let result = &execution.step_results[index];
            let checks = (|| {
                if result.outcome == StepOutcome::DeadlineExpired {
                    return Vec::new();
                }
                let step = experiment
                    .steps
                    .iter()
                    .find(|step| step.id == result.step_id);
                if step.is_some_and(|step| step.protocol.definition().tolerates_cut_responses)
                    && (result.observation.as_ref().is_some_and(StepObservation::is_truncated)
                        || matches!(result.outcome, StepOutcome::TransportError {
                            transport_phase: Some(crate::adapters::http::transport::FailurePhase::DuringBodyRead),
                            ..
                        }))
                {
                    return Vec::new();
                }
                let operation_id = step.and_then(crate::experiment::types::Step::operation_key).unwrap_or_default();
                let declared_statuses = step.map_or(&[][..], crate::experiment::types::Step::declared_statuses);
                let context = OracleContext {
                    current_step: result,
                    previous_steps: &execution.step_results[..index],
                    case_id: &execution.case_id,
                    step_outputs: &outputs,
                    operation_id,
                    declared_statuses,
                    schema_cache,
                };
                let malformed = matches!(&plan, ExecutedPlan::Malform { step_id, .. } if step_id == &result.step_id);
                let cli = step.is_some_and(|step| step.protocol.definition().runs_processes);
                let responds = step.is_some_and(|step| step.protocol.definition().observes == crate::adapters::registry::Observes::Response);
                let edited = matches!(
                    &plan,
                    ExecutedPlan::Fuzz { step_id, json_example: Some(crate::experiment::types::JsonExample::Edits { .. }), .. }
                        | ExecutedPlan::BodyCase { step_id, .. }
                        if step_id == &result.step_id
                );
                let body_broken = edited && responds;
                let super::expectations::CaseExpectations { file_changed, expectations } = match step {
                    Some(step) => super::expectations::case_expectations(step, &plan),
                    None => super::expectations::CaseExpectations { file_changed: false, expectations: Vec::new() },
                };
                let refuses = expectations.iter().any(|expect| matches!(expect, crate::experiment::types::MutatorExpect::Refuses));
                let envfile = envfile_evidence.filter(|evidence| evidence.step_id == result.step_id);
                let spec_case = match &plan {
                    ExecutedPlan::Envar { step_id, variable, case, value } if step_id == &result.step_id => {
                        use crate::artifacts::EnvarCase;
                        match (case, step.and_then(|step| spec_rule(step, variable))) {
                            (EnvarCase::Spec(_), _) => {
                                Some(SpecJudgement::Refuses(variable, value.as_deref().unwrap_or_default()))
                            }
                            (EnvarCase::Unset, Some(rule)) if rule.required => Some(SpecJudgement::Refuses(variable, "")),
                            (EnvarCase::Unset, Some(_)) => Some(SpecJudgement::Defaults(variable)),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                let mut checks: Vec<_> = step
                    .into_iter()
                    .flat_map(|step| &step.oracles)
                    .map(|oracle| CaseCheck {
                        oracle: oracle.clone(),
                        evaluation: if malformed || edited || spec_case.is_some() || envfile.is_some() || !expectations.is_empty() {
                            OracleEvaluation { verdict: Verdict::Skipped, observed: None, reason: None, schema_location: None, element: None }
                        } else {
                            evaluate_check(oracle, &context)
                        },
                        record_observation_on_pass: false,
                    })
                    .collect();
                if let Some(judgement) = spec_case {
                    let (id, expect, evaluation) = match judgement {
                        SpecJudgement::Refuses(variable, value) => {
                            (STARTUP_REFUSES_RULE, ExpectCondition::Refused, cli_checks::startup_refuses(result, variable, value))
                        }
                        SpecJudgement::Defaults(variable) => {
                            (STARTUP_DEFAULTS_RULE, ExpectCondition::StartsWithDefault, cli_checks::startup_defaults(result, variable))
                        }
                    };
                    checks.push(CaseCheck {
                        oracle: OracleDecl {
                            id: id.into(),
                            oracle_type: OracleType::Assert,
                            kind: None,
                            setup: false,
                            select: Some(ObservationSelector::ProcessReady),
                            when_condition: None,
                            expect: Some(expect),
                            record_reference: None,
                        },
                        evaluation,
                        record_observation_on_pass: true,
                    });
                }
                if body_broken {
                    checks.push(CaseCheck {
                        oracle: OracleDecl {
                            id: BODY_HANDLED_RULE.into(),
                            oracle_type: OracleType::Assert,
                            kind: None,
                            setup: false,
                            select: Some(ObservationSelector::Status),
                            when_condition: None,
                            expect: Some(ExpectCondition::Handled),
                            record_reference: None,
                        },
                        evaluation: http_checks::body_handled(result),
                        record_observation_on_pass: true,
                    });
                }
                if refuses {
                    let (id, select, expect, evaluation) = if cli {
                        (FILE_REFUSES_RULE, ObservationSelector::ProcessExitCode, ExpectCondition::RefusesFile, cli_checks::file_refuses(result))
                    } else {
                        (HTTP_REFUSES_RULE, ObservationSelector::Status, ExpectCondition::ClientError, http_checks::http_refuses(result))
                    };
                    checks.push(CaseCheck {
                        oracle: OracleDecl {
                            id: id.into(),
                            oracle_type: OracleType::Assert,
                            kind: None,
                            setup: false,
                            select: Some(select),
                            when_condition: None,
                            expect: Some(expect),
                            record_reference: None,
                        },
                        evaluation,
                        record_observation_on_pass: true,
                    });
                }
                for expect in &expectations {
                    if let crate::experiment::types::MutatorExpect::Assert(oracle) = expect {
                        checks.push(CaseCheck {
                            oracle: (**oracle).clone(),
                            evaluation: evaluate_check(oracle, &context),
                            record_observation_on_pass: true,
                        });
                    }
                }
                if file_changed && !refuses {
                    checks.push(CaseCheck {
                        oracle: OracleDecl {
                            id: FILE_HANDLED_RULE.into(),
                            oracle_type: OracleType::Assert,
                            kind: None,
                            setup: false,
                            select: Some(ObservationSelector::ProcessExitCode),
                            when_condition: None,
                            expect: Some(ExpectCondition::EndsCleanly),
                            record_reference: None,
                        },
                        evaluation: cli_checks::file_handled(result),
                        record_observation_on_pass: true,
                    });
                }
                if let Some(evidence) = envfile {
                    checks.push(CaseCheck {
                        oracle: OracleDecl {
                            id: ENVFILE_REFUSES_RULE.into(),
                            oracle_type: OracleType::Assert,
                            kind: None,
                            setup: false,
                            select: Some(ObservationSelector::ProcessReady),
                            when_condition: None,
                            expect: Some(ExpectCondition::Refused),
                            record_reference: None,
                        },
                        evaluation: cli_checks::envfile_refuses(result, evidence),
                        record_observation_on_pass: true,
                    });
                }
                if malformed {
                    checks.push(CaseCheck {
                        oracle: OracleDecl {
                            id: WIRE_HANDLED_RULE.into(),
                            oracle_type: OracleType::Assert,
                            kind: None,
                            setup: false,
                            select: Some(ObservationSelector::Status),
                            when_condition: None,
                            expect: Some(ExpectCondition::Handled),
                            record_reference: None,
                        },
                        evaluation: http_checks::wire_handled(result),
                        record_observation_on_pass: true,
                    });
                }
                if let ExecutedPlan::Variant {
                    step_id,
                    replay: Some(variant),
                    ..
                } = &plan
                {
                    if step_id == &result.step_id && variant.expects_rejection() && responds {
                        let oracle = OracleDecl {
                            id: SCHEMA_REJECTION_RULE.into(),
                            oracle_type: OracleType::Assert,
                            kind: None,
                            setup: false,
                            select: Some(ObservationSelector::Status),
                            when_condition: None,
                            expect: Some(ExpectCondition::Rejected),
                            record_reference: None,
                        };
                        checks.push(CaseCheck {
                            evaluation: evaluate_check(&oracle, &context),
                            record_observation_on_pass: true,
                            oracle,
                        });
                    }
                }
                let expectation = match &plan {
                    ExecutedPlan::Example { example_id, step_id, expect_status, .. } =>
                        Some((step_id, format!("example:{example_id}"), *expect_status)),
                    ExecutedPlan::Fuzz { step_id, key_expectation: Some((key, status)), .. } =>
                        Some((step_id, format!("fuzz:key:{key}"), *status)),
                    _ => None,
                };
                if let Some((_, id, status)) = expectation.filter(|(step, _, _)| *step == &result.step_id) {
                        let oracle = OracleDecl {
                            id,
                            oracle_type: OracleType::Assert,
                            kind: None,
                            setup: false,
                            select: Some(ObservationSelector::Status),
                            when_condition: None,
                            expect: Some(ExpectCondition::Equals(Expected::Literal(serde_json::Value::from(
                                status,
                            )))),
                            record_reference: None,
                        };
                        checks.push(CaseCheck {
                            evaluation: evaluate_check(&oracle, &context),
                            record_observation_on_pass: true,
                            oracle,
                        });
                }
                checks
            })();
            checks_by_step.push(checks);
        }
        Self {
            execution,
            plan,
            checks: checks_by_step,
            process_exit: None,
            changes: Vec::new(),
        }
    }

    pub(crate) fn setup_failure(&self) -> Option<(usize, usize)> {
        if !matches!(self.plan, ExecutedPlan::Baseline) {
            return None;
        }
        self.checks.iter().enumerate().find_map(|(step, checks)| {
            checks
                .iter()
                .position(|check| check.oracle.setup && check.evaluation.verdict != Verdict::Pass)
                .map(|check| (step, check))
        })
    }

    pub(crate) fn is_incomplete(&self) -> bool {
        self.execution.step_results.iter().enumerate().any(|(index, step)| {
            let judged = self.checks.get(index).is_some_and(|checks| {
                checks.iter().any(|check| {
                    check.oracle.id == WIRE_HANDLED_RULE && check.evaluation.verdict != Verdict::Inconclusive
                })
            });
            let finished = match step.outcome {
                StepOutcome::Completed => usable_response(&step.observation),
                StepOutcome::SkippedAfterRefusal { .. } => true,
                _ => false,
            };
            let every_copy = step.copies.iter().all(|copy| {
                copy.outcome == StepOutcome::Completed && usable_response(&copy.observation)
            });
            !judged && !(finished && every_copy)
        }) || self
            .checks
            .iter()
            .flatten()
            .any(|check| check.evaluation.verdict == Verdict::Inconclusive)
    }

    pub(crate) fn deadline_expired(&self) -> bool {
        self.execution.step_results.last()
            .is_some_and(|step| step.outcome == StepOutcome::DeadlineExpired)
    }

    pub(crate) fn failures(
        &self,
    ) -> impl Iterator<Item = (usize, usize, &super::ViolationCategory)> + '_ {
        self.checks
            .iter()
            .enumerate()
            .flat_map(move |(step, checks)| {
                checks
                    .iter()
                    .enumerate()
                    .filter_map(move |(check, result)| match &result.evaluation.verdict {
                        Verdict::Fail { category } => Some((step, check, category)),
                        _ => None,
                    })
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Passed,
    Failed,
    Incomplete,
}

impl RunStatus {
    pub(crate) fn classify(setup_failed: bool, has_findings: bool, incomplete: bool) -> Self {
        match (setup_failed, has_findings, incomplete) {
            (true, _, _) | (false, false, true) => Self::Incomplete,
            (false, true, _) => Self::Failed,
            (false, false, false) => Self::Passed,
        }
    }

    pub(crate) fn for_case(case: &EvaluatedCase) -> Self {
        Self::classify(
            case.setup_failure().is_some(),
            case.failures().next().is_some(),
            case.is_incomplete(),
        )
    }
}


#[cfg(test)]
mod tests {
    use super::{RunStatus, StepObservation};
    use crate::adapters::cli::{CliObservation, ProcessDiagnostic};
    use crate::adapters::cli::ProcessStatusOperation;
    use crate::execution::runner::{StepOutcome, StepResult};

    fn cli_result(diagnostic: ProcessDiagnostic, ready: Option<bool>, timed_out: bool) -> StepResult {
        StepResult {
            step_id: "app".into(),
            outcome: StepOutcome::Completed,
            observation: Some(StepObservation::Cli(CliObservation {
                exit_code: -1,
                stdout: String::new(),
                stderr: String::new(),
                timed_out,
                ready,
                stopped_code: (ready == Some(true)).then_some(-1),
                process_diagnostic: Some(diagnostic),
            })),
            extracted_outputs: Default::default(),
            sensitive_response: false,
            request_diagnostic: None,
            readiness_failure: None,
            copies: Vec::new(),
        }
    }

    #[test]
    fn unavailable_status_is_incomplete_without_oracles_and_is_redacted_in_json() {
        use super::{EvaluatedCase, ExecutedPlan};
        use crate::execution::runner::CaseResult;
        use serde_json::json;

        let raw = crate::config::parse(r#"
version: 1
experiment:
  name: process-diagnostic
  max_cases: 1
  protocols: {}
  steps:
    - {id: app, protocol: cli, command: [/bin/true]}
"#).unwrap();
        let experiment = crate::experiment::resolve_experiment(
            raw, &Default::default(), std::path::Path::new("."),
        ).unwrap();
        let diagnostic = ProcessDiagnostic::StatusError {
            operation: ProcessStatusOperation::TryWait,
            message: "cannot wait for hidden-value".into(),
            os_error: Some(10),
        };
        let case = EvaluatedCase::new(
            &experiment,
            CaseResult {
                case_id: "case".into(),
                step_results: vec![cli_result(diagnostic, None, false)],
                was_executed: true,
                requests_sent: 1,
            },
            ExecutedPlan::Baseline,
            &Default::default(),
        );
        assert!(case.checks[0].is_empty());
        assert_eq!(RunStatus::for_case(&case), RunStatus::Incomplete);
        let record = crate::artifacts::regression_record(&experiment, &case, 0, &["hidden-value".into()]);
        let json = serde_json::to_value(record).unwrap();
        assert_eq!(json["step_results"][0]["process_diagnostic"], json!({
            "kind": "status_error", "operation": "try_wait",
            "message": "cannot wait for [hidden]", "os_error": 10
        }));
    }

    #[test]
    fn classifies_combined_outcomes() {
        assert_eq!(RunStatus::classify(false, false, false), RunStatus::Passed);
        assert_eq!(
            RunStatus::classify(false, false, true),
            RunStatus::Incomplete
        );
        assert_eq!(RunStatus::classify(false, true, true), RunStatus::Failed);
        assert_eq!(RunStatus::classify(true, true, true), RunStatus::Incomplete);
    }
}
