use crate::adapters::cli::envbreak::CaseEvidence as EnvFileEvidence;
use crate::adapters::cli::{CliObservation, ProcessDiagnostic};
use crate::execution::runner::{CaseResult, StepOutcome};
use crate::experiment::selectors::ObservationSelector;
use crate::experiment::types::{
    ExpectCondition, Expected, Experiment, OracleDecl, OracleType, ReplacementValue,
};
use crate::mutation::RegressionVariant;
use crate::observation::{SelectedValue, StepObservation};

use super::schema_validator::SchemaValidatorCache;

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

pub(crate) fn expect_rule(protocol: &str) -> &'static str {
    if protocol == "cli" {
        FILE_EXPECT_RULE
    } else {
        HTTP_EXPECT_RULE
    }
}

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
    fn confirms_http_refusal(&self) -> bool {
        self.evaluation.verdict == Verdict::Pass
            && matches!(self.oracle.select, Some(ObservationSelector::Status))
            && matches!(self.oracle.expect, Some(
                ExpectCondition::ClientError | ExpectCondition::Rejected
                | ExpectCondition::Equals(_) | ExpectCondition::OneOf(_)
            ))
    }
}

fn usable_response(observation: &Option<StepObservation>) -> bool {
    observation.as_ref().is_some_and(|response| {
        !response.is_truncated() && !response.as_cli().is_some_and(CliObservation::is_incomplete)
    })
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
                if step.is_some_and(|step| step.protocol == crate::experiment::types::ProtocolKind::HttpRaw)
                    && (result.observation.as_ref().is_some_and(StepObservation::is_truncated)
                        || matches!(result.outcome, StepOutcome::TransportError {
                            transport_phase: Some(crate::adapters::http::transport::FailurePhase::DuringBodyRead),
                            ..
                        }))
                {
                    return Vec::new();
                }
                let operation_id = step.map(|s| s.operation_key.as_str()).unwrap_or("");
                let declared_statuses = step.map(|s| s.declared_statuses.as_slice()).unwrap_or(&[]);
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
                let cli = step.is_some_and(|step| step.protocol == crate::experiment::types::ProtocolKind::Cli);
                let edited = matches!(
                    &plan,
                    ExecutedPlan::Fuzz { step_id, json_example: Some(crate::experiment::types::JsonExample::Edits { .. }), .. }
                        | ExecutedPlan::BodyCase { step_id, .. }
                        if step_id == &result.step_id
                );
                let body_broken = edited && !cli;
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
                            (STARTUP_REFUSES_RULE, ExpectCondition::Refused, startup_refuses(result, variable, value))
                        }
                        SpecJudgement::Defaults(variable) => {
                            (STARTUP_DEFAULTS_RULE, ExpectCondition::StartsWithDefault, startup_defaults(result, variable))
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
                        evaluation: body_handled(result),
                        record_observation_on_pass: true,
                    });
                }
                if refuses {
                    let (id, select, expect, evaluation) = if cli {
                        (FILE_REFUSES_RULE, ObservationSelector::ProcessExitCode, ExpectCondition::RefusesFile, file_refuses(result))
                    } else {
                        (HTTP_REFUSES_RULE, ObservationSelector::Status, ExpectCondition::ClientError, http_refuses(result))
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
                        evaluation: file_handled(result),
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
                        evaluation: envfile_refuses(result, evidence),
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
                        evaluation: wire_handled(result),
                        record_observation_on_pass: true,
                    });
                }
                if let ExecutedPlan::Variant {
                    step_id,
                    replay: Some(variant),
                    ..
                } = &plan
                {
                    if step_id == &result.step_id && variant.expects_rejection() && !cli {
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

const ECHO_MARKER: &str = "nadir";

fn process_diagnostic_verdict(run: &CliObservation) -> Option<OracleEvaluation> {
    let diagnosis = run.exit_diagnostic()?;
    let (verdict, reason) = match diagnosis {
        ProcessDiagnostic::Signaled { .. } => (
            Verdict::Fail { category: super::ViolationCategory::Crash },
            None,
        ),
        ProcessDiagnostic::StatusError { .. } => (
            Verdict::Inconclusive,
            Some("process status unavailable"),
        ),
        ProcessDiagnostic::SpawnError { .. } => (
            Verdict::Inconclusive,
            Some("process failed to start"),
        ),
    };
    Some(OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(diagnosis.to_string()))),
        reason,
        schema_location: None,
        element: None,
    })
}

fn file_handled(result: &crate::execution::runner::StepResult) -> OracleEvaluation {
    use super::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(StepObservation::Cli(run)) = &result.observation else {
        return OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None };
    };
    if let Some(evaluation) = process_diagnostic_verdict(run) {
        return evaluation;
    }
    if run.ready == Some(true) {
        return verdict(Verdict::Pass, "started (ready)".into());
    }
    if run.timed_out {
        let observed = if run.ready.is_some() {
            "neither ready nor exited before the timeout"
        } else {
            "did not exit before the timeout"
        };
        return verdict(Verdict::Fail { category: Unresponsive }, observed.into());
    }
    if run.exit_code == 101 || run.exit_code < 0 {
        return verdict(Verdict::Fail { category: Crash }, format!("exited {} (panic or signal)", run.exit_code));
    }
    verdict(Verdict::Pass, format!("exited {}", run.exit_code))
}

fn file_refuses(result: &crate::execution::runner::StepResult) -> OracleEvaluation {
    use super::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(StepObservation::Cli(run)) = &result.observation else {
        return OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None };
    };
    if let Some(evaluation) = process_diagnostic_verdict(run) {
        return evaluation;
    }
    if run.ready == Some(true) {
        return verdict(Verdict::Fail { category: AcceptedInvalidConfig }, "started (ready)".into());
    }
    if run.timed_out {
        return verdict(Verdict::Fail { category: Unresponsive }, "neither refused nor exited before the timeout".into());
    }
    if run.exit_code == 101 || run.exit_code < 0 {
        return verdict(Verdict::Fail { category: Crash }, format!("exited {} (panic or signal)", run.exit_code));
    }
    if run.exit_code == 0 {
        return verdict(Verdict::Fail { category: AcceptedInvalidConfig }, "exited 0".into());
    }
    verdict(Verdict::Pass, format!("exited {}", run.exit_code))
}

fn startup_refuses(result: &crate::execution::runner::StepResult, variable: &str, value: &str) -> OracleEvaluation {
    use super::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(StepObservation::Cli(run)) = &result.observation else {
        return OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None };
    };
    if let Some(evaluation) = process_diagnostic_verdict(run) {
        return evaluation;
    }
    let output = format!("{}\n{}", run.stdout, run.stderr);
    if run.ready == Some(true) {
        return verdict(Verdict::Fail { category: AcceptedInvalidConfig }, "started (ready)".into());
    }
    if run.timed_out {
        return verdict(Verdict::Fail { category: Unresponsive }, "neither ready nor exited before the timeout".into());
    }
    if run.exit_code == 101 || run.exit_code < 0 {
        return verdict(Verdict::Fail { category: Crash }, format!("exited {} (panic or signal)", run.exit_code));
    }
    if run.exit_code == 0 {
        return verdict(Verdict::Fail { category: AcceptedInvalidConfig }, "exited 0".into());
    }
    let token = crate::adapters::cli::osvalue::echo_token(value);
    if token.contains(ECHO_MARKER) && output.contains(&token) {
        return verdict(Verdict::Fail { category: Security }, format!("exited {}, echoing the value", run.exit_code));
    }
    if !output.contains(variable) {
        return verdict(Verdict::Fail { category: Assertion }, format!("exited {} without naming {variable}", run.exit_code));
    }
    verdict(Verdict::Pass, format!("exited {}, naming {variable}", run.exit_code))
}

fn envfile_refuses(
    result: &crate::execution::runner::StepResult,
    evidence: EnvFileEvidence<'_>,
) -> OracleEvaluation {
    use crate::adapters::cli::envbreak::Location;
    use super::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(StepObservation::Cli(run)) = &result.observation else {
        return OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None };
    };
    if let Some(evaluation) = process_diagnostic_verdict(run) {
        return evaluation;
    }
    let output = format!("{}\n{}", run.stdout, run.stderr);
    if run.ready == Some(true) {
        return verdict(Verdict::Fail { category: AcceptedInvalidConfig }, "started (ready)".into());
    }
    if run.timed_out {
        return verdict(Verdict::Fail { category: Unresponsive }, "neither ready nor exited before the timeout".into());
    }
    if run.exit_code == 101 || run.exit_code < 0 {
        return verdict(Verdict::Fail { category: Crash }, format!("exited {} (panic or signal)", run.exit_code));
    }
    if run.exit_code == 0 {
        return verdict(Verdict::Fail { category: AcceptedInvalidConfig }, "exited 0".into());
    }
    if evidence.token.is_some_and(|token| output.contains(token)) {
        return verdict(Verdict::Fail { category: Security }, format!("exited {}, printing the value", run.exit_code));
    }
    let file = evidence.file;
    let name = std::path::Path::new(file).file_name().and_then(|name| name.to_str()).unwrap_or(file);
    let (expected, found) = match evidence.location {
        Location::Line(line) => (format!("line {line}"), output.contains(&format!("line {line}"))),
        Location::File => (name.to_owned(), output.contains(name)),
    };
    if !found {
        return verdict(Verdict::Fail { category: Assertion }, format!("exited {} without naming {expected}", run.exit_code));
    }
    verdict(Verdict::Pass, format!("exited {}, naming {expected}", run.exit_code))
}

fn startup_defaults(result: &crate::execution::runner::StepResult, variable: &str) -> OracleEvaluation {
    use super::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(StepObservation::Cli(run)) = &result.observation else {
        return OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None };
    };
    if let Some(evaluation) = process_diagnostic_verdict(run) {
        return evaluation;
    }
    let last = |text: &str| text.lines().rfind(|line| !line.trim().is_empty()).map(str::to_owned);
    let last_line = last(&run.stderr).or_else(|| last(&run.stdout)).unwrap_or_default();
    match (run.ready, run.timed_out, run.exit_code) {
        (Some(true), _, _) => verdict(Verdict::Pass, "started with the default (ready)".into()),
        (None, false, 0) => verdict(Verdict::Pass, "exited 0 with the default".into()),
        (_, true, _) => verdict(Verdict::Fail { category: Unresponsive }, "neither ready nor exited before the timeout".into()),
        (_, _, code) if code == 101 || code < 0 => {
            verdict(Verdict::Fail { category: Crash }, format!("exited {code} (panic or signal) without {variable}"))
        }
        (_, _, code) => verdict(
            Verdict::Fail { category: Assertion },
            format!("exited {code} without {variable}, which has a default: {last_line}"),
        ),
    }
}

fn http_refuses(result: &crate::execution::runner::StepResult) -> OracleEvaluation {
    use super::ViolationCategory::*;
    let evaluation = body_handled(result);
    let status = match (&result.outcome, result.observation.as_ref().and_then(|observation| observation.http_status())) {
        (StepOutcome::Completed, Some(status)) => status,
        _ => return evaluation,
    };
    if !matches!(evaluation.verdict, Verdict::Pass) || (400..500).contains(&status) {
        return evaluation;
    }
    OracleEvaluation { verdict: Verdict::Fail { category: Assertion }, ..evaluation }
}

fn body_handled(result: &crate::execution::runner::StepResult) -> OracleEvaluation {
    use crate::adapters::http::transport::TransportReason;
    use crate::observation::SelectedValue;
    let evaluation = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    match (&result.outcome, result.observation.as_ref().and_then(|observation| observation.http_status())) {
        (StepOutcome::Completed, Some(status)) if (500..600).contains(&status) => {
            evaluation(Verdict::Fail { category: super::ViolationCategory::ServerError }, format!("HTTP {status}"))
        }
        (StepOutcome::Completed, Some(status)) => evaluation(Verdict::Pass, format!("HTTP {status}")),
        (StepOutcome::TransportError { transport_reason: Some(TransportReason::Timeout), .. }, _) => evaluation(
            Verdict::Fail { category: super::ViolationCategory::Unresponsive },
            "no answer before the timeout".into(),
        ),
        (StepOutcome::TransportError { transport_reason: Some(TransportReason::ConnectionClosed | TransportReason::Reset), .. }, _) => {
            evaluation(
                Verdict::Fail { category: super::ViolationCategory::Unresponsive },
                "closed the connection without an answer".into(),
            )
        }
        _ => OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None },
    }
}

fn wire_handled(result: &crate::execution::runner::StepResult) -> OracleEvaluation {
    use crate::adapters::http::transport::TransportReason;
    use crate::observation::SelectedValue;
    let evaluation = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    match (&result.outcome, result.observation.as_ref().and_then(|observation| observation.http_status())) {
        (StepOutcome::Completed, Some(status)) if (500..600).contains(&status) => evaluation(
            Verdict::Fail { category: super::ViolationCategory::ServerError },
            format!("HTTP {status}"),
        ),
        (StepOutcome::Completed, Some(status)) => evaluation(Verdict::Pass, format!("HTTP {status}")),
        (StepOutcome::TransportError { transport_reason: Some(TransportReason::ConnectionClosed), .. }, _) => {
            evaluation(Verdict::Pass, "connection closed".into())
        }
        (StepOutcome::TransportError { transport_reason: Some(TransportReason::Reset), .. }, _) => {
            evaluation(Verdict::Pass, "connection reset".into())
        }
        (StepOutcome::TransportError { transport_reason: Some(TransportReason::Timeout), .. }, _) => evaluation(
            Verdict::Fail { category: super::ViolationCategory::Unresponsive },
            "no answer and no close before the timeout".into(),
        ),
        (StepOutcome::TransportError { error, .. }, _) => evaluation(Verdict::Inconclusive, error.clone()),
        _ => OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None },
    }
}

#[cfg(test)]
mod tests {
    use super::{CliObservation, ProcessDiagnostic, RunStatus, StepObservation};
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
    fn cli_rules_distinguish_signals_from_unavailable_status() {
        use super::{envfile_refuses, startup_defaults, startup_refuses, EnvFileEvidence, SelectedValue, Verdict};
        use crate::adapters::cli::envbreak::Location;
        use crate::evaluation::ViolationCategory::{AcceptedInvalidConfig, Crash, Unresponsive};

        let evidence = EnvFileEvidence {
            step_id: "app",
            file: ".env",
            name: "case",
            base_sha256: "",
            location: Location::File,
            token: None,
        };
        let status_error = ProcessDiagnostic::StatusError {
            operation: ProcessStatusOperation::TryWait,
            message: "child status unavailable".into(),
            os_error: None,
        };
        let signal = ProcessDiagnostic::Signaled { signal: 15 };
        for (run, verdict, detail) in [
            (cli_result(signal.clone(), Some(false), false), Verdict::Fail { category: Crash }, "signal 15"),
            (cli_result(status_error.clone(), None, false), Verdict::Inconclusive, "child status unavailable"),
            (
                cli_result(ProcessDiagnostic::SpawnError {
                    message: "could not start the test command".into(),
                    os_error: None,
                }, Some(false), false),
                Verdict::Inconclusive,
                "could not start",
            ),
        ] {
            for evaluation in [
                startup_refuses(&run, "MODE", "invalid"),
                startup_defaults(&run, "MODE"),
                envfile_refuses(&run, evidence),
            ] {
                assert_eq!(evaluation.verdict, verdict);
                assert!(matches!(
                    evaluation.observed,
                    Some(SelectedValue::Present(serde_json::Value::String(message)))
                        if message.contains(detail)
                ));
            }
        }
        let ready = cli_result(signal, Some(true), false);
        assert_eq!(startup_defaults(&ready, "MODE").verdict, Verdict::Pass);
        assert_eq!(
            envfile_refuses(&ready, evidence).verdict,
            Verdict::Fail { category: AcceptedInvalidConfig },
        );
        let timed_out = cli_result(status_error, Some(false), true);
        assert_eq!(
            startup_refuses(&timed_out, "MODE", "invalid").verdict,
            Verdict::Fail { category: Unresponsive },
        );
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

    #[test]
    fn startup_refuses_wants_a_clean_named_exit_without_the_value() {
        use super::{startup_refuses, Verdict};
        use crate::adapters::cli::CliObservation;
        use crate::evaluation::ViolationCategory::*;
        use crate::execution::runner::{StepOutcome, StepResult};
        use crate::observation::StepObservation;
        let run = |exit_code, stderr: &str, ready, timed_out| StepResult {
            step_id: "serve".into(),
            outcome: StepOutcome::Completed,
            observation: Some(StepObservation::Cli(CliObservation {
                exit_code,
                stdout: String::new(),
                stderr: stderr.into(),
                timed_out,
                ready: Some(ready),
                stopped_code: ready.then_some(0),
                process_diagnostic: None,
            })),
            extracted_outputs: Default::default(),
            sensitive_response: false,
            request_diagnostic: None,
            readiness_failure: None,
            copies: Vec::new(),
        };
        let verdict = |result| startup_refuses(&result, "MODE", "nadir-invalid").verdict;
        assert_eq!(verdict(run(1, "MODE (process): must be dev or prod", false, false)), Verdict::Pass);
        assert_eq!(verdict(run(0, "", true, false)), Verdict::Fail { category: AcceptedInvalidConfig });
        assert_eq!(verdict(run(101, "panicked", false, false)), Verdict::Fail { category: Crash });
        assert_eq!(verdict(run(-1, "", false, false)), Verdict::Fail { category: Crash });
        assert_eq!(verdict(run(-1, "", false, true)), Verdict::Fail { category: Unresponsive });
        assert_eq!(verdict(run(0, "MODE bad", false, false)), Verdict::Fail { category: AcceptedInvalidConfig });
        assert_eq!(verdict(run(1, "bad MODE nadir-invalid", false, false)), Verdict::Fail { category: Security });
        assert_eq!(verdict(run(1, "something failed", false, false)), Verdict::Fail { category: Assertion });
        let plain = startup_refuses(&run(1, "MODE must be dev or prod", false, false), "MODE", " dev ");
        assert_eq!(plain.verdict, Verdict::Pass);
    }

    #[test]
    fn wire_handled_accepts_answers_and_closes_and_flags_5xx_and_silence() {
        use super::{wire_handled, Verdict};
        use crate::evaluation::ViolationCategory;
        use crate::adapters::http::transport::{FailurePhase, HttpObservation, TransportReason};
        use crate::execution::runner::{StepOutcome, StepResult};
        use crate::observation::StepObservation;
        let answered = |status| StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "axum".into(),
            outcome: StepOutcome::Completed,
            observation: Some(StepObservation::Http(HttpObservation {
                status,
                headers: Vec::new(),
                body: Vec::new(),
                truncated: false,
            })),
            extracted_outputs: Default::default(),
            sensitive_response: false,
            copies: Vec::new(),
        };
        let lost = |reason| StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "axum".into(),
            outcome: StepOutcome::TransportError {
                error: "lost".into(),
                transport_reason: Some(reason),
                transport_phase: Some(FailurePhase::BeforeHeaders),
            },
            observation: None,
            extracted_outputs: Default::default(),
            sensitive_response: false,
            copies: Vec::new(),
        };
        assert_eq!(wire_handled(&answered(400)).verdict, Verdict::Pass);
        assert_eq!(wire_handled(&answered(200)).verdict, Verdict::Pass);
        assert_eq!(wire_handled(&lost(TransportReason::ConnectionClosed)).verdict, Verdict::Pass);
        assert_eq!(wire_handled(&lost(TransportReason::Reset)).verdict, Verdict::Pass);
        assert_eq!(
            wire_handled(&answered(502)).verdict,
            Verdict::Fail { category: ViolationCategory::ServerError }
        );
        assert_eq!(
            wire_handled(&lost(TransportReason::Timeout)).verdict,
            Verdict::Fail { category: ViolationCategory::Unresponsive }
        );
        assert_eq!(wire_handled(&lost(TransportReason::ConnectionFailed)).verdict, Verdict::Inconclusive);
    }
}
