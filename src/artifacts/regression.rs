use super::{CaseRecord, StepResultRecord, VerdictRecord};
use crate::adapters::cli::ProcessDiagnostic;
use crate::evaluation::case::EvaluatedCase;
use crate::evaluation::{length_of, resolve_expectation, Verdict};
use crate::execution::runner::{CaseResult, StepOutcome};
use crate::experiment::selectors::{JsonPathSegment, ObservationSelector, OutputSource};
use crate::experiment::types::{ExpectCondition, Expected, Experiment};
use crate::inspect::{redact_values, HIDDEN_PLACEHOLDER};
use crate::observation::{SelectedValue, StepObservation};

pub(crate) fn regression_record<'a>(
    experiment: &Experiment,
    evaluated: &'a EvaluatedCase,
    number: u32,
    diagnostic_secrets: &'a [String],
) -> CaseRecord {
    let case = &evaluated.execution;
    let mut secret_values: Vec<&str> = diagnostic_secrets.iter().map(String::as_str).collect();
    for step in &case.step_results {
        if let Some(source) = experiment
            .steps
            .iter()
            .find(|source| source.id == step.step_id)
        {
            for declaration in source
                .outputs
                .iter()
                .filter(|output| output.secret || step.sensitive_response)
            {
                if let Some(value) = step.extracted_outputs.get(&declaration.name) {
                    collect_secret_strings(value, &mut secret_values);
                }
            }
        }
    }

    let step_results = case
        .step_results
        .iter()
        .zip(&evaluated.checks)
        .map(|(step, checks)| {
            let cli = step.observation.as_ref().and_then(StepObservation::as_cli);
            let outcome = outcome_label(&step.outcome, step.observation.as_ref());
            let oracle_verdicts = checks
                .iter()
                .map(|check| {
                    let (verdict, category) = match &check.evaluation.verdict {
                        Verdict::Pass => ("pass", None),
                        Verdict::Skipped => ("skipped", None),
                        Verdict::Inconclusive => ("inconclusive", None),
                        Verdict::Fail { category } => ("fail", Some(format!("{category:?}"))),
                    };
                    let mut expected = None;
                    let mut observed = None;
                    if verdict == "fail"
                        || verdict == "inconclusive"
                        || (verdict == "skipped" && check.oracle.setup)
                    {
                        observed = step
                            .observation
                            .as_ref()
                            .and_then(|observation| observation.http_status())
                            .map(|status| format!("HTTP {status}"));
                    }
                    if verdict == "fail"
                        || verdict == "inconclusive"
                        || (verdict == "pass" && check.record_observation_on_pass)
                    {
                        match (&check.oracle.select, &check.oracle.expect) {
                            (Some(selector), Some(expect)) => {
                                let (source, selector) = match selector {
                                    ObservationSelector::Step { step_id, selector } => {
                                        (step_id, selector.as_ref())
                                    }
                                    selector => (&step.step_id, selector),
                                };
                                let is_secret = experiment
                                    .steps
                                    .iter()
                                    .filter(|step| &step.id == source)
                                    .flat_map(|step| &step.outputs)
                                    .any(|output| {
                                        output.secret
                                            && matches!(&output.from, OutputSource::Response(from) if selectors_overlap(from, selector))
                                    })
                                    || expect.outputs().any(|(step_id, output_name)| {
                                        secret_output(experiment, case, step_id, output_name)
                                    });
                                let sensitive_response_data =
                                    !selects_http_status(selector)
                                        && case.step_results.iter().any(|step| {
                                            &step.step_id == source && step.sensitive_response
                                        });
                                if is_secret || sensitive_response_data {
                                    expected = Some(HIDDEN_PLACEHOLDER.into());
                                    observed = Some(HIDDEN_PLACEHOLDER.into());
                                } else {
                                    expected = Some(expectation_text(expect, Some(&Resolution { case, secret_values: &secret_values })));
                                    observed = match &check.evaluation.observed {
                                        Some(SelectedValue::Present(value)) => {
                                            let shown = diagnostic_value(value, &secret_values);
                                            Some(match check.evaluation.element {
                                                Some(index) => format!("element {index}: {shown}"),
                                                None => shown,
                                            })
                                        }
                                        Some(SelectedValue::Missing) => Some("field absent".into()),
                                        Some(SelectedValue::Unavailable(error)) => {
                                            Some(error.description().into())
                                        }
                                        None => observed,
                                    };
                                }
                            }
                            _ => {
                                expected = Some(match check.oracle.oracle_type {
                                    crate::experiment::types::OracleType::OpenApi => {
                                        let declared = experiment
                                            .steps
                                            .iter()
                                            .find(|source| source.id == step.step_id)
                                            .map(|source| source.declared_statuses.as_slice())
                                            .unwrap_or(&[]);
                                        openapi_expectation(declared)
                                    }
                                    crate::experiment::types::OracleType::OpenApiSchema => {
                                        "response conforms to declared OpenAPI schema".into()
                                    }
                                    crate::experiment::types::OracleType::RecordAbsent => {
                                        "record absent".into()
                                    }
                                    crate::experiment::types::OracleType::Assert => {
                                        "assertion can be evaluated".into()
                                    }
                                });
                            }
                        }
                    }
                    VerdictRecord {
                        oracle_id: check.oracle.id.clone(),
                        verdict: verdict.into(),
                        category,
                        expected,
                        observed,
                        reason: check.evaluation.reason.map(str::to_owned),
                        schema_location: check.evaluation.schema_location.clone(),
                    }
                })
                .collect();
            let (transport_reason, transport_phase) = match &step.outcome {
                StepOutcome::TransportError {
                    transport_reason: reason,
                    transport_phase: phase,
                    ..
                } => (*reason, *phase),
                _ => (None, None),
            };
            let mut process_diagnostic = cli.and_then(|run| run.process_diagnostic.clone());
            if let Some(message) = process_diagnostic.as_mut().and_then(ProcessDiagnostic::message_mut) {
                *message = redact_values(message, secret_values.iter().copied());
            }
            StepResultRecord {
                step_id: step.step_id.clone(),
                outcome: outcome.into(),
                status: step.observation.as_ref().and_then(|observation| observation.http_status()),
                body_sha256: None,
                extracted_outputs: Default::default(),
                oracle_verdicts,
                transport_reason,
                transport_phase,
                process_diagnostic,
                readiness_failure: step.readiness_failure,
                copies: step
                    .copies
                    .iter()
                    .map(|copy| super::CopyRecord {
                        outcome: outcome_label(&copy.outcome, copy.observation.as_ref()).into(),
                        status: copy.observation.as_ref().and_then(StepObservation::http_status),
                    })
                    .collect(),
            }
        })
        .collect();

    CaseRecord {
        artifact_version: match evaluated.plan {
            crate::evaluation::case::ExecutedPlan::Corpus(_) => CaseRecord::CORPUS_VERSION,
            crate::evaluation::case::ExecutedPlan::Malform { .. } => CaseRecord::MALFORM_VERSION,
            crate::evaluation::case::ExecutedPlan::BodyCase { .. }
            | crate::evaluation::case::ExecutedPlan::Fuzz { .. } =>
                CaseRecord::SOURCE_FINGERPRINTS_VERSION,
            crate::evaluation::case::ExecutedPlan::EnvFile { .. } => CaseRecord::ENVFILE_VERSION,
            crate::evaluation::case::ExecutedPlan::Envar { .. } => CaseRecord::ENVAR_VERSION,
            crate::evaluation::case::ExecutedPlan::Example { json_example: Some(_), .. } =>
                CaseRecord::JSON_EXAMPLE_VERSION,
            _ => CaseRecord::CURRENT_VERSION,
        },
        case_id: case.case_id.clone(),
        case_number: number,
        step_results,
        coverage_snapshot_sha256: None,
        regression_plan: None,
        process_exit: evaluated.process_exit.clone(),
        changes: evaluated.changes.clone(),
    }
}

fn selects_http_status(selector: &ObservationSelector) -> bool {
    match selector {
        ObservationSelector::Status => true,
        ObservationSelector::Copies(inner) => selects_http_status(inner),
        _ => false,
    }
}

fn collect_secret_strings<'a>(value: &'a serde_json::Value, secrets: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(value) if !value.is_empty() => secrets.push(value),
        serde_json::Value::Array(values) => {
            for value in values {
                collect_secret_strings(value, secrets);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                collect_secret_strings(value, secrets);
            }
        }
        _ => {}
    }
}

fn outcome_label(outcome: &StepOutcome, observation: Option<&StepObservation>) -> &'static str {
    let cli = observation.and_then(StepObservation::as_cli);
    match outcome {
        StepOutcome::Completed if cli.is_some_and(|run| run.timed_out) => "process_timeout",
        StepOutcome::Completed if cli.is_some_and(|run| matches!(run.process_diagnostic, Some(ProcessDiagnostic::SpawnError { .. }))) => {
            "process_spawn_error"
        }
        StepOutcome::Completed if observation.is_some_and(StepObservation::is_truncated) => "response_limit",
        StepOutcome::Completed => "completed",
        StepOutcome::DeadlineExpired => "deadline_expired",
        StepOutcome::Skipped { .. } | StepOutcome::SkippedPendingRefusal { .. } => "skipped (required output unavailable)",
        StepOutcome::SkippedAfterRefusal { .. } => "skipped (a previous step refused the input)",
        StepOutcome::TransportError { .. } => "transport_error",
        StepOutcome::InputError { .. } => "input_error",
        StepOutcome::ExtractionError { .. } => "extraction_error",
    }
}

struct Resolution<'a> {
    case: &'a CaseResult,
    secret_values: &'a [&'a str],
}

fn expectation_text(expect: &ExpectCondition, resolution: Option<&Resolution<'_>>) -> String {
    let value = |expected: &Expected| match resolution {
        Some(resolution) => expected_text(expected, resolution.case, resolution.secret_values),
        None => expected.to_string(),
    };
    match expect {
        ExpectCondition::Equals(expected) => value(expected),
        ExpectCondition::OneOf(options) => options.iter().map(value).collect::<Vec<_>>().join(" or "),
        ExpectCondition::NotEquals(expected) => format!("not {}", value(expected)),
        ExpectCondition::Matches(pattern) => format!("matches {pattern}"),
        ExpectCondition::LengthEquals(Expected::Literal(count)) => format!("length {count}"),
        ExpectCondition::LengthEquals(expected) => match resolution {
            Some(resolution) => {
                let length = resolve_expectation(expected, &resolution.case.case_id, &resolution.case.step_results)
                    .as_ref()
                    .and_then(length_of)
                    .map_or("unavailable".to_owned(), |length| length.to_string());
                format!("length of {expected} ({length})")
            }
            None => format!("length of {expected}"),
        },
        ExpectCondition::Contains(expected) => format!("contains {}", value(expected)),
        ExpectCondition::Each { condition, .. } => format!("each: {}", expectation_text(condition, None)),
        ExpectCondition::Count { condition, comparison } => format!("count of {}: {comparison}", expectation_text(condition, None)),
        ExpectCondition::Exists => "present".into(),
        ExpectCondition::Rejected => "rejection (status >= 400)".into(),
        ExpectCondition::Refused => {
            "an exit before ready with a non-zero code, naming the variable, without echoing the value".into()
        }
        ExpectCondition::StartsWithDefault => "a start with the documented default (ready, or exit 0 without service)".into(),
        ExpectCondition::RefusesFile => {
            "a refusal of the file: not ready, a non-zero exit, without a panic, a signal or a hang".into()
        }
        ExpectCondition::EndsCleanly => {
            "a clean end, accepting or refusing the file, without a panic, a signal or a hang".into()
        }
        ExpectCondition::ClientError => "a refusal: an HTTP 4xx before the timeout".into(),
        ExpectCondition::Handled => "an answer without a 5xx, or a closed connection, before the timeout".into(),
        ExpectCondition::Absent => "absent".into(),
    }
}

fn secret_output(experiment: &Experiment, case: &CaseResult, step_id: &str, output_name: &str) -> bool {
    case.step_results.iter().any(|step| step.step_id == step_id && step.sensitive_response)
        || experiment
        .steps
        .iter()
        .filter(|step| step.id == step_id)
        .flat_map(|step| &step.outputs)
        .any(|output| output.secret && output.name == output_name)
}

fn expected_text(expected: &Expected, case: &CaseResult, secrets: &[&str]) -> String {
    match resolve_expectation(expected, &case.case_id, &case.step_results) {
        Some(value) => diagnostic_value(&value, secrets),
        None => format!("{expected} (unavailable)"),
    }
}

fn selectors_overlap(first: &ObservationSelector, second: &ObservationSelector) -> bool {
    match (first, second) {
        (ObservationSelector::Body(first), ObservationSelector::Body(second)) => {
            body_path_starts_with(first, second) || body_path_starts_with(second, first)
        }
        (ObservationSelector::Body(_), ObservationSelector::Text)
        | (ObservationSelector::Text, ObservationSelector::Body(_)) => true,
        (first, second) => first == second,
    }
}

fn body_path_starts_with(longer: &[JsonPathSegment], prefix: &[JsonPathSegment]) -> bool {
    let same = |a: &JsonPathSegment, b: &JsonPathSegment| {
        a == b
            || matches!(
                (a, b),
                (JsonPathSegment::Each, JsonPathSegment::Index(_)) | (JsonPathSegment::Index(_), JsonPathSegment::Each)
            )
    };
    longer.len() >= prefix.len() && longer.iter().zip(prefix).all(|(a, b)| same(a, b))
}

fn openapi_expectation(declared: &[u16]) -> String {
    let statuses = if declared.is_empty() || declared.contains(&0) {
        "any status".to_string()
    } else {
        let list: Vec<String> = declared.iter().map(u16::to_string).collect();
        format!("declared status ({})", list.join(", "))
    };
    format!("{statuses}, no 5xx, valid JSON")
}

fn diagnostic_value(value: &serde_json::Value, secrets: &[&str]) -> String {
    match value {
        serde_json::Value::String(value)
            if secrets.iter().any(|&secret| {
                value.as_str() == secret || (secret.len() >= 4 && value.contains(secret))
            }) =>
        {
            HIDDEN_PLACEHOLDER.into()
        }
        serde_json::Value::String(value) if value.len() > 160 => "[text omitted]".into(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            "[structured value omitted]".into()
        }
        _ => value.to_string(),
    }
}
