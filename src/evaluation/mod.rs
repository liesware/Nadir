use std::collections::HashMap;

use crate::adapters::http::transport::HttpObservation;
use crate::observation::StepObservation;
use crate::execution::runner::StepResult;
use crate::experiment::selectors::ObservationSelector;
use crate::experiment::types::{ExpectCondition, Expected, OracleDecl, OracleType};
use crate::observation::{ObservationError, SelectedValue};

use serde_json::Value;
pub mod case;
pub(crate) mod changes;
pub(crate) mod expectations;
pub mod schema_validator;

use schema_validator::{ResponseCheck, SchemaValidatorCache};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail { category: ViolationCategory },
    Skipped,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ViolationCategory {
    Conformance,
    Security,
    Assertion,
    ServerError,
    Unresponsive,
    AcceptedInvalidConfig,
    Crash,
}

pub struct OracleContext<'a> {
    pub current_step: &'a StepResult,
    pub previous_steps: &'a [StepResult],
    pub case_id: &'a str,
    pub step_outputs: &'a HashMap<String, Value>,
    pub operation_id: &'a str,
    pub declared_statuses: &'a [u16],
    pub schema_cache: &'a SchemaValidatorCache,
}

pub(crate) struct OracleEvaluation {
    pub verdict: Verdict,
    pub observed: Option<SelectedValue>,
    pub reason: Option<&'static str>,
    pub schema_location: Option<String>,
    pub element: Option<usize>,
}

pub fn evaluate_oracle(oracle: &OracleDecl, ctx: &OracleContext<'_>) -> Verdict {
    evaluate_check(oracle, ctx).verdict
}

pub fn evaluate_assert(oracle: &OracleDecl, ctx: &OracleContext<'_>) -> Verdict {
    evaluate_rule(OracleType::Assert, oracle, ctx).verdict
}

pub fn evaluate_record_absent(oracle: &OracleDecl, ctx: &OracleContext<'_>) -> Verdict {
    evaluate_rule(OracleType::RecordAbsent, oracle, ctx).verdict
}

pub(crate) fn evaluate_check(oracle: &OracleDecl, ctx: &OracleContext<'_>) -> OracleEvaluation {
    if ctx.current_step.copies.is_empty() || !judges_each_copy(oracle) {
        return evaluate_rule(oracle.oracle_type.clone(), oracle, ctx);
    }
    let mut inconclusive = None;
    let mut passed = None;
    let mut skipped = None;
    for (index, copy) in ctx.current_step.copies.iter().enumerate() {
        let view = StepResult {
            step_id: ctx.current_step.step_id.clone(),
            outcome: copy.outcome.clone(),
            observation: copy.observation.clone(),
            request_diagnostic: None,
            readiness_failure: None,
            extracted_outputs: ctx.current_step.extracted_outputs.clone(),
            sensitive_response: ctx.current_step.sensitive_response,
            copies: Vec::new(),
        };
        let copy_ctx = OracleContext {
            current_step: &view,
            previous_steps: ctx.previous_steps,
            case_id: ctx.case_id,
            step_outputs: ctx.step_outputs,
            operation_id: ctx.operation_id,
            declared_statuses: ctx.declared_statuses,
            schema_cache: ctx.schema_cache,
        };
        let evaluation = evaluate_rule(oracle.oracle_type.clone(), oracle, &copy_ctx);
        match evaluation.verdict {
            Verdict::Fail { .. } => return OracleEvaluation { element: Some(index), ..evaluation },
            Verdict::Inconclusive => {
                inconclusive.get_or_insert(OracleEvaluation { element: Some(index), ..evaluation });
            }
            Verdict::Skipped => {
                skipped.get_or_insert(evaluation);
            }
            Verdict::Pass => {
                passed.get_or_insert(evaluation);
            }
        }
    }
    inconclusive.or(passed).or(skipped).unwrap_or_else(|| evaluate_rule(oracle.oracle_type.clone(), oracle, ctx))
}

fn judges_each_copy(oracle: &OracleDecl) -> bool {
    match oracle.oracle_type {
        OracleType::Assert => oracle.select.as_ref().is_some_and(|selector| {
            !matches!(selector, ObservationSelector::Copies(_) | ObservationSelector::Step { .. })
        }),
        OracleType::OpenApi | OracleType::OpenApiSchema | OracleType::RecordAbsent => true,
    }
}

fn evaluate_rule(
    oracle_type: OracleType,
    oracle: &OracleDecl,
    ctx: &OracleContext<'_>,
) -> OracleEvaluation {
    let make = |verdict, observed, reason| OracleEvaluation {
        verdict,
        observed,
        reason,
        schema_location: None,
        element: None,
    };
    if matches!(ctx.current_step.outcome, crate::execution::runner::StepOutcome::SkippedAfterRefusal { .. }) {
        return make(Verdict::Skipped, None, Some("a previous step refused the input"));
    }
    let across_copies = matches!(oracle.select, Some(ObservationSelector::Copies(_))) && !ctx.current_step.copies.is_empty();
    if let (false, Err(error)) = (across_copies, available_response(ctx.current_step)) {
        return make(
            Verdict::Inconclusive,
            Some(SelectedValue::Unavailable(error)),
            Some(error.description()),
        );
    }
    if let Some(when) = &oracle.when_condition {
        match resolve_observation_selector(&when.select, ctx) {
            SelectedValue::Unavailable(error) => {
                return make(
                    Verdict::Inconclusive,
                    Some(SelectedValue::Unavailable(error)),
                    Some(error.description()),
                );
            }
            SelectedValue::Present(value) if values_equal(&value, &when.equals) => {}
            _ => return make(Verdict::Skipped, None, Some("condition did not match")),
        }
    }
    match oracle_type {
        OracleType::OpenApi => make(
            evaluate_openapi(ctx.current_step.observation.as_ref().and_then(StepObservation::as_http), ctx.declared_statuses),
            None,
            None,
        ),
        OracleType::OpenApiSchema => schema_evaluation(
            ctx.current_step.observation.as_ref().and_then(StepObservation::as_http),
            ctx.operation_id,
            ctx.schema_cache,
        ),
        OracleType::Assert => {
            let (Some(selector), Some(expect)) = (&oracle.select, &oracle.expect) else {
                return make(
                    Verdict::Inconclusive,
                    None,
                    Some("assertion has no selector or expectation"),
                );
            };
            let observed = resolve_observation_selector(selector, ctx);
            if let SelectedValue::Unavailable(error) = observed {
                return make(
                    Verdict::Inconclusive,
                    Some(observed),
                    Some(error.description()),
                );
            }
            let Some(expected) = expect
                .expected()
                .iter()
                .map(|expected| resolve_expectation(expected, ctx.case_id, ctx.previous_steps.iter().chain([ctx.current_step])))
                .collect::<Option<Vec<_>>>()
            else {
                return make(
                    Verdict::Inconclusive,
                    Some(observed),
                    Some("expected value from a previous step's output is unavailable"),
                );
            };
            let (pass, observed, element) = match (expect, observed) {
                (ExpectCondition::Each { condition, paired }, SelectedValue::Present(Value::Array(items))) => {
                    match failing_element(condition, paired, &items, &expected) {
                        Some(index) => (false, SelectedValue::Present(items[index].clone()), Some(index)),
                        None => (true, SelectedValue::Present(Value::Array(items)), None),
                    }
                }
                (ExpectCondition::Count { condition, comparison }, SelectedValue::Present(Value::Array(items))) => {
                    let found = items
                        .iter()
                        .filter(|item| judge(condition, &SelectedValue::Present((*item).clone()), &expected))
                        .count();
                    (comparison.accepts(found), SelectedValue::Present(Value::from(found)), None)
                }
                (expect, observed) => (judge(expect, &observed, &expected), observed, None),
            };
            let verdict = if pass {
                Verdict::Pass
            } else if oracle.kind == Some(crate::experiment::types::OracleKind::Security) {
                Verdict::Fail { category: ViolationCategory::Security }
            } else {
                Verdict::Fail {
                    category: ViolationCategory::Assertion,
                }
            };
            OracleEvaluation { element, ..make(verdict, Some(observed), None) }
        }
        OracleType::RecordAbsent => {
            let response = ctx
                .current_step
                .observation
                .as_ref()
                .and_then(StepObservation::as_http);
            match response.map(|response| response.status) {
                Some(404) => make(Verdict::Pass, None, None),
                Some(200) if oracle.record_reference.as_ref().is_none_or(|selector| {
                    matches!(resolve_observation_selector(selector, ctx), SelectedValue::Present(value) if !value.is_null())
                }) => make(Verdict::Fail { category: ViolationCategory::Security }, None, None),
                _ => make(Verdict::Inconclusive, None, Some("response did not establish record presence")),
            }
        }
    }
}

pub fn evaluate_openapi(observation: Option<&HttpObservation>, declared: &[u16]) -> Verdict {
    let Some(response) = observation.filter(|response| !response.truncated) else {
        return Verdict::Inconclusive;
    };
    if (500..600).contains(&response.status) {
        return Verdict::Fail {
            category: ViolationCategory::ServerError,
        };
    }
    let documented = declared.is_empty()
        || declared.contains(&0)
        || declared.contains(&response.status);
    let json = response
        .headers
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case("content-type") && value.contains("json"));
    if !(200..600).contains(&response.status)
        || !documented
        || (json
            && !response.body.is_empty()
            && crate::formats::json::decode(&response.body).is_err())
    {
        Verdict::Fail {
            category: ViolationCategory::Conformance,
        }
    } else {
        Verdict::Pass
    }
}

pub fn evaluate_openapi_schema(
    observation: Option<&HttpObservation>,
    operation_id: &str,
    schema_cache: &SchemaValidatorCache,
) -> Verdict {
    schema_evaluation(observation, operation_id, schema_cache).verdict
}

fn schema_evaluation(
    observation: Option<&HttpObservation>,
    operation_id: &str,
    schema_cache: &SchemaValidatorCache,
) -> OracleEvaluation {
    let make = |verdict, reason, schema_location| OracleEvaluation {
        verdict,
        observed: None,
        reason,
        schema_location, element: None,
    };
    let fail = |reason, location| {
        make(
            Verdict::Fail {
                category: ViolationCategory::Conformance,
            },
            Some(reason),
            location,
        )
    };
    let Some(response) = observation.filter(|response| !response.truncated) else {
        return make(
            Verdict::Inconclusive,
            Some("response unavailable or truncated"),
            None,
        );
    };
    let response_location = || Some(format!("response {}", response.status));
    let Some(check) = schema_cache
        .get(operation_id)
        .and_then(|responses| responses.get(&response.status))
    else {
        return fail(
            "status is not declared in the OpenAPI contract",
            response_location(),
        );
    };
    match check {
        ResponseCheck::Bodyless if response.body.is_empty() => make(Verdict::Pass, None, None),
        ResponseCheck::Bodyless => fail("response must have no body", response_location()),
        ResponseCheck::Json(_) if response.body.is_empty() => {
            fail("response requires a JSON body", response_location())
        }
        ResponseCheck::Json(validator) => match crate::formats::json::decode(&response.body) {
            Err(_) => fail("response body is not valid JSON", response_location()),
            Ok(instance) => match validator.validate(&instance) {
                Ok(()) => make(Verdict::Pass, None, None),
                Err(error) => fail(
                    "response does not match the declared schema",
                    Some(format!(
                        "response {} schema {}",
                        response.status,
                        error.location()
                    )),
                ),
            },
        },
    }
}

pub(crate) fn resolve_expectation<'a>(
    expected: &Expected,
    case_id: &str,
    steps: impl IntoIterator<Item = &'a StepResult>,
) -> Option<Value> {
    match expected {
        Expected::Literal(value) => Some(value.clone()),
        Expected::CaseId => Some(Value::String(case_id.to_owned())),
        Expected::Output { step_id, output_name } => steps
            .into_iter()
            .find(|step| &step.step_id == step_id)
            .and_then(|step| step.extracted_outputs.get(output_name))
            .cloned(),
    }
}

fn judge(expect: &ExpectCondition, observed: &SelectedValue, expected: &[Value]) -> bool {
    match (expect, observed) {
        (ExpectCondition::Equals(_) | ExpectCondition::OneOf(_), SelectedValue::Present(actual)) => {
            expected.iter().any(|value| values_equal(actual, value))
        }
        (ExpectCondition::NotEquals(_), SelectedValue::Present(actual)) => {
            expected.iter().all(|value| !values_equal(actual, value))
        }
        (ExpectCondition::Matches(pattern), SelectedValue::Present(Value::String(text))) => pattern.is_match(text),
        (ExpectCondition::LengthEquals(target), SelectedValue::Present(actual)) => {
            let wanted = match target {
                Expected::Literal(count) => count.as_u64().and_then(|count| usize::try_from(count).ok()),
                _ => expected.first().and_then(length_of),
            };
            length_of(actual).is_some_and(|length| Some(length) == wanted)
        }
        (ExpectCondition::Contains(_), SelectedValue::Present(actual)) => {
            expected.first().is_some_and(|needle| contains(actual, needle))
        }
        (ExpectCondition::Exists, SelectedValue::Present(_))
        | (ExpectCondition::Absent, SelectedValue::Missing) => true,
        (ExpectCondition::Rejected, SelectedValue::Present(actual)) => {
            actual.as_u64().is_some_and(|status| status >= 400)
        }
        _ => false,
    }
}

fn failing_element(
    condition: &ExpectCondition,
    paired: &[(String, String)],
    items: &[Value],
    expected: &[Value],
) -> Option<usize> {
    let declared = condition.expected();
    items.iter().enumerate().position(|(index, item)| {
        let per_element = declared
            .iter()
            .zip(expected)
            .map(|(declaration, value)| match declaration {
                Expected::Output { step_id, output_name }
                    if paired.iter().any(|(step, output)| step == step_id && output == output_name) =>
                {
                    value.as_array().filter(|list| list.len() == items.len()).map(|list| list[index].clone())
                }
                _ => Some(value.clone()),
            })
            .collect::<Option<Vec<_>>>();
        per_element.is_none_or(|values| !judge(condition, &SelectedValue::Present(item.clone()), &values))
    })
}

pub(crate) fn length_of(value: &Value) -> Option<usize> {
    match value {
        Value::String(text) => Some(text.chars().count()),
        Value::Array(items) => Some(items.len()),
        _ => None,
    }
}

fn contains(haystack: &Value, needle: &Value) -> bool {
    match (haystack, needle) {
        (Value::String(text), Value::String(part)) => text.contains(part.as_str()),
        (Value::Array(items), needle) => items.iter().any(|item| values_equal(item, needle)),
        _ => false,
    }
}

fn values_equal(first: &Value, second: &Value) -> bool {
    match (first, second) {
        (Value::Number(first), Value::Number(second)) if first.is_f64() || second.is_f64() => first
            .as_f64()
            .zip(second.as_f64())
            .is_some_and(|(first, second)| (first - second).abs() < f64::EPSILON),
        _ => first == second,
    }
}

fn available_response(step: &StepResult) -> Result<&StepObservation, ObservationError> {
    if step.outcome != crate::execution::runner::StepOutcome::Completed {
        return Err(ObservationError::NoResponse);
    }
    let response = step
        .observation
        .as_ref()
        .ok_or(ObservationError::NoResponse)?;
    if response.is_truncated() {
        Err(ObservationError::ResponseLimit)
    } else {
        Ok(response)
    }
}

pub(crate) fn resolve_observation_selector(
    selector: &ObservationSelector,
    ctx: &OracleContext<'_>,
) -> SelectedValue {
    let (selector, step) = match selector {
        ObservationSelector::Step { step_id, selector } => {
            let Some(step) = ctx
                .previous_steps
                .iter()
                .find(|step| &step.step_id == step_id)
            else {
                return SelectedValue::Unavailable(ObservationError::NoResponse);
            };
            (selector.as_ref(), step)
        }
        selector => (selector, ctx.current_step),
    };
    if let ObservationSelector::Copies(inner) = selector {
        let observations: Vec<Option<&StepObservation>> = match step.copies.is_empty() {
            true => match available_response(step) {
                Ok(response) => vec![Some(response)],
                Err(error) => return SelectedValue::Unavailable(error),
            },
            false => step.copies.iter().map(|copy| copy.observation.as_ref()).collect(),
        };
        let values = observations
            .into_iter()
            .map(|observation| match observation.map(|observation| observation.select(inner)) {
                Some(SelectedValue::Present(value)) => value,
                _ => Value::Null,
            })
            .collect();
        return SelectedValue::Present(Value::Array(values));
    }
    match available_response(step) {
        Ok(response) => response.select(selector),
        Err(error) => SelectedValue::Unavailable(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::http::transport::HttpObservation;
    use crate::execution::runner::{StepOutcome, StepResult};
    use crate::experiment::types::WhenCondition;
    use std::collections::HashMap;

    fn make_step_result(status: u16, body: &[u8]) -> StepResult {
        StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "test".into(),
            outcome: StepOutcome::Completed,
            observation: Some(StepObservation::Http(HttpObservation {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: body.to_vec(),
                truncated: false,
            })),
            extracted_outputs: HashMap::new(),
            sensitive_response: false,
            copies: Vec::new(),
        }
    }

    static EMPTY_OUTPUTS: std::sync::LazyLock<HashMap<String, Value>> =
        std::sync::LazyLock::new(HashMap::new);
    static EMPTY_SCHEMA_CACHE: std::sync::LazyLock<SchemaValidatorCache> =
        std::sync::LazyLock::new(SchemaValidatorCache::new);

    fn make_ctx<'a>(step: &'a StepResult) -> OracleContext<'a> {
        OracleContext {
            current_step: step,
            previous_steps: &[],
            case_id: "case-1",
            step_outputs: &EMPTY_OUTPUTS,
            operation_id: "",
            declared_statuses: &[],
            schema_cache: &EMPTY_SCHEMA_CACHE,
        }
    }

    #[test]
    fn test_openapi_flags_server_errors_and_undocumented_statuses() {
        let oracle = OracleDecl {
            id: "openapi".into(),
            oracle_type: OracleType::OpenApi,
            kind: None,
            setup: false,
            select: None,
            when_condition: None,
            expect: None,
            record_reference: None,
        };
        let evaluate = |status: u16, declared: &[u16]| {
            let step = make_step_result(status, b"");
            evaluate_oracle(
                &oracle,
                &OracleContext {
                    declared_statuses: declared,
                    ..make_ctx(&step)
                },
            )
        };
        let server_error = Verdict::Fail {
            category: ViolationCategory::ServerError,
        };
        let conformance = Verdict::Fail {
            category: ViolationCategory::Conformance,
        };
        assert_eq!(evaluate(500, &[200, 404]), server_error);
        assert_eq!(evaluate(503, &[200, 503]), server_error);
        assert_eq!(evaluate(503, &[]), server_error);
        assert_eq!(evaluate(418, &[200, 404]), conformance);
        assert_eq!(evaluate(404, &[200, 404]), Verdict::Pass);
        assert_eq!(evaluate(418, &[0, 200]), Verdict::Pass);
        assert_eq!(evaluate(500, &[0, 200]), server_error);
        assert_eq!(evaluate(418, &[]), Verdict::Pass);
    }

    #[test]
    fn test_openapi_pass_matching_status() {
        let step = make_step_result(200, br#"{"ok": true}"#);
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "openapi".into(),
            oracle_type: OracleType::OpenApi,
            kind: None,
            setup: false,
            select: None,
            when_condition: None,
            expect: None,
            record_reference: None,
        };
        assert_eq!(evaluate_oracle(&oracle, &ctx), Verdict::Pass);
    }

    #[test]
    fn test_openapi_fail_invalid_json() {
        let step = make_step_result(200, b"not json");
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "openapi".into(),
            oracle_type: OracleType::OpenApi,
            kind: None,
            setup: false,
            select: None,
            when_condition: None,
            expect: None,
            record_reference: None,
        };
        assert_eq!(
            evaluate_oracle(&oracle, &ctx),
            Verdict::Fail {
                category: ViolationCategory::Conformance
            }
        );
    }

    #[test]
    fn test_openapi_inconclusive_on_transport_error() {
        let step = StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "test".into(),
            outcome: StepOutcome::TransportError {
                error: "timeout".into(),
                transport_reason: Some(crate::adapters::http::transport::TransportReason::Timeout),
                transport_phase: None,
            },
            observation: None,
            extracted_outputs: HashMap::new(),
            sensitive_response: false,
            copies: Vec::new(),
        };
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "openapi".into(),
            oracle_type: OracleType::OpenApi,
            kind: None,
            setup: false,
            select: None,
            when_condition: None,
            expect: None,
            record_reference: None,
        };
        assert_eq!(evaluate_oracle(&oracle, &ctx), Verdict::Inconclusive);
    }

    #[test]
    fn test_assert_equals_pass() {
        let step = make_step_result(200, br#"{"value": "hello"}"#);
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "eq".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(ObservationSelector::Body(vec!["value".into()])),
            when_condition: None,
            expect: Some(ExpectCondition::Equals(Expected::Literal(Value::String("hello".into())))),
            record_reference: None,
        };
        assert_eq!(evaluate_oracle(&oracle, &ctx), Verdict::Pass);
    }

    #[test]
    fn expectations_compare_with_a_previous_step_output_or_are_inconclusive_without_it() {
        let current = make_step_result(200, br#"{"plaintext": "hola", "nonce": "n-2"}"#);
        let mut encrypt = make_step_result(200, b"{}");
        encrypt.step_id = "encrypt".into();
        encrypt.extracted_outputs.insert("sent".into(), Value::String("hola".into()));
        encrypt.extracted_outputs.insert("nonce".into(), Value::String("n-1".into()));
        let previous = [encrypt];
        let output = |name: &str| Expected::Output { step_id: "encrypt".into(), output_name: name.into() };
        let verdict = |field: &str, expect: ExpectCondition, steps: &[StepResult]| {
            let oracle = OracleDecl {
                id: "round-trip".into(),
                oracle_type: OracleType::Assert,
                kind: None,
                setup: false,
                select: Some(ObservationSelector::Body(vec![field.into()])),
                when_condition: None,
                expect: Some(expect),
                record_reference: None,
            };
            evaluate_oracle(&oracle, &OracleContext { previous_steps: steps, ..make_ctx(&current) })
        };
        let failed = Verdict::Fail { category: ViolationCategory::Assertion };
        assert_eq!(verdict("plaintext", ExpectCondition::Equals(output("sent")), &previous), Verdict::Pass);
        assert_eq!(verdict("nonce", ExpectCondition::Equals(output("nonce")), &previous), failed);
        assert_eq!(verdict("nonce", ExpectCondition::NotEquals(output("nonce")), &previous), Verdict::Pass);
        assert_eq!(verdict("plaintext", ExpectCondition::NotEquals(output("sent")), &previous), failed);
        assert_eq!(verdict("absent", ExpectCondition::NotEquals(output("nonce")), &previous), failed);
        assert_eq!(
            verdict("plaintext", ExpectCondition::OneOf(vec![Expected::Literal(Value::from(1)), output("sent")]), &previous),
            Verdict::Pass
        );
        assert_eq!(verdict("plaintext", ExpectCondition::Equals(output("sent")), &[]), Verdict::Inconclusive);
        assert_eq!(verdict("plaintext", ExpectCondition::Equals(output("other")), &previous), Verdict::Inconclusive);
    }

    #[test]
    fn matches_length_and_contains_judge_texts_lists_and_other_steps() {
        let current = make_step_result(200, br#"{"token": "tok_abc", "digits": "4111", "items": [1, "x"], "number": 7}"#);
        let mut encrypt = make_step_result(200, b"{}");
        encrypt.step_id = "encrypt".into();
        encrypt.extracted_outputs.insert("sent".into(), Value::String("9999".into()));
        let previous = [encrypt];
        let verdict = |field: &str, expect: ExpectCondition, steps: &[StepResult]| {
            let oracle = OracleDecl {
                id: "format".into(),
                oracle_type: OracleType::Assert,
                kind: None,
                setup: false,
                select: Some(ObservationSelector::Body(vec![field.into()])),
                when_condition: None,
                expect: Some(expect),
                record_reference: None,
            };
            evaluate_oracle(&oracle, &OracleContext { previous_steps: steps, ..make_ctx(&current) })
        };
        let failed = Verdict::Fail { category: ViolationCategory::Assertion };
        let pattern = |source: &str| ExpectCondition::Matches(crate::experiment::types::Pattern::new(source).unwrap());
        let literal = |value: Value| Expected::Literal(value);
        let sent = Expected::Output { step_id: "encrypt".into(), output_name: "sent".into() };
        for (field, expect, expected) in [
            ("token", pattern("^tok_"), Verdict::Pass),
            ("token", pattern("^[0-9]+$"), failed.clone()),
            ("number", pattern("7"), failed.clone()),
            ("absent", pattern("."), failed.clone()),
            ("digits", ExpectCondition::LengthEquals(literal(Value::from(4))), Verdict::Pass),
            ("items", ExpectCondition::LengthEquals(literal(Value::from(2))), Verdict::Pass),
            ("token", ExpectCondition::LengthEquals(literal(Value::from(4))), failed.clone()),
            ("number", ExpectCondition::LengthEquals(literal(Value::from(1))), failed.clone()),
            ("digits", ExpectCondition::LengthEquals(sent.clone()), Verdict::Pass),
            ("token", ExpectCondition::LengthEquals(sent.clone()), failed.clone()),
            ("token", ExpectCondition::Contains(literal(Value::from("abc"))), Verdict::Pass),
            ("items", ExpectCondition::Contains(literal(Value::from("x"))), Verdict::Pass),
            ("items", ExpectCondition::Contains(literal(Value::from(2))), failed.clone()),
            ("number", ExpectCondition::Contains(literal(Value::from(7))), failed.clone()),
        ] {
            assert_eq!(verdict(field, expect.clone(), &previous), expected, "{field} {expect:?}");
        }
        assert_eq!(verdict("digits", ExpectCondition::LengthEquals(sent), &[]), Verdict::Inconclusive);
    }

    #[test]
    fn each_judges_every_element_and_pairs_projected_outputs_by_position() {
        let current = make_step_result(200, br#"{"items": [{"c": "1111"}, {"c": "22"}, {"c": "333"}], "flat": "x"}"#);
        let mut encrypt = make_step_result(200, b"{}");
        encrypt.step_id = "encrypt".into();
        encrypt.extracted_outputs.insert("sent".into(), serde_json::json!(["aaaa", "bb", "ccc"]));
        encrypt.extracted_outputs.insert("short".into(), serde_json::json!(["aaaa", "bb"]));
        encrypt.extracted_outputs.insert("whole".into(), Value::from("zz"));
        let previous = [encrypt];
        let output = |name: &str| Expected::Output { step_id: "encrypt".into(), output_name: name.into() };
        let paired = |names: &[&str]| names.iter().map(|name| ("encrypt".to_owned(), (*name).to_owned())).collect::<Vec<_>>();
        let evaluate = |selector: ObservationSelector, condition: ExpectCondition, pairs: Vec<(String, String)>| {
            let oracle = OracleDecl {
                id: "each".into(),
                oracle_type: OracleType::Assert,
                kind: None,
                setup: false,
                select: Some(selector),
                when_condition: None,
                expect: Some(ExpectCondition::Each { condition: Box::new(condition), paired: pairs }),
                record_reference: None,
            };
            evaluate_check(&oracle, &OracleContext { previous_steps: &previous, ..make_ctx(&current) })
        };
        let codes = ObservationSelector::Body(vec!["items".into(), crate::experiment::selectors::JsonPathSegment::Each, "c".into()]);
        let pattern = |source: &str| ExpectCondition::Matches(crate::experiment::types::Pattern::new(source).unwrap());
        let failed = Verdict::Fail { category: ViolationCategory::Assertion };

        let same_length = evaluate(codes.clone(), ExpectCondition::LengthEquals(output("sent")), paired(&["sent"]));
        assert_eq!(same_length.verdict, Verdict::Pass);
        let digits = evaluate(codes.clone(), pattern("^[0-9]+$"), Vec::new());
        assert_eq!(digits.verdict, Verdict::Pass);
        let ones = evaluate(codes.clone(), pattern("^1+$"), Vec::new());
        assert_eq!((ones.verdict, ones.element), (failed.clone(), Some(1)));
        assert_eq!(ones.observed, Some(SelectedValue::Present(Value::from("22"))));
        let uneven = evaluate(codes.clone(), ExpectCondition::LengthEquals(output("short")), paired(&["short"]));
        assert_eq!((uneven.verdict, uneven.element), (failed.clone(), Some(0)));
        let unpaired = evaluate(codes.clone(), ExpectCondition::NotEquals(output("whole")), Vec::new());
        assert_eq!(unpaired.verdict, Verdict::Pass);
        let not_a_list = evaluate(ObservationSelector::Body(vec!["flat".into()]), pattern("x"), Vec::new());
        assert_eq!(not_a_list.verdict, failed);
        let empty = make_step_result(200, br#"{"items": []}"#);
        let oracle = OracleDecl {
            id: "each".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(codes),
            when_condition: None,
            expect: Some(ExpectCondition::Each { condition: Box::new(pattern("^1")), paired: Vec::new() }),
            record_reference: None,
        };
        assert_eq!(evaluate_oracle(&oracle, &make_ctx(&empty)), Verdict::Pass);
    }

    #[test]
    fn responses_of_a_step_that_never_ran_are_unavailable_not_a_list_of_nulls() {
        use crate::experiment::types::CountComparison;
        let mut skipped = make_step_result(200, b"{}");
        skipped.outcome = StepOutcome::Skipped { reason: "required output 'once.token' not available".into() };
        skipped.observation = None;
        let statuses = ObservationSelector::Copies(Box::new(ObservationSelector::Status));
        assert!(matches!(resolve_observation_selector(&statuses, &make_ctx(&skipped)), SelectedValue::Unavailable(_)));
        let oracle = OracleDecl {
            id: "someone-gets-it".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(statuses),
            when_condition: None,
            expect: Some(ExpectCondition::Count {
                condition: Box::new(ExpectCondition::Equals(Expected::Literal(Value::from(200)))),
                comparison: CountComparison::AtLeast(1),
            }),
            record_reference: None,
        };
        assert_eq!(evaluate_oracle(&oracle, &make_ctx(&skipped)), Verdict::Inconclusive);
        let mut later = make_step_result(200, b"{}");
        later.step_id = "after".into();
        let previous = [StepResult { step_id: "race".into(), ..skipped }];
        let across = ObservationSelector::Step { step_id: "race".into(), selector: Box::new(oracle.select.clone().unwrap()) };
        let oracle = OracleDecl { select: Some(across), ..oracle };
        assert_eq!(evaluate_oracle(&oracle, &OracleContext { previous_steps: &previous, ..make_ctx(&later) }), Verdict::Inconclusive);
    }

    #[test]
    fn responses_across_copies_count_and_mark_missing_copies_as_null() {
        use crate::execution::runner::CopyResult;
        use crate::experiment::types::CountComparison;
        let answered = |status: u16| CopyResult {
            outcome: StepOutcome::Completed,
            observation: make_step_result(status, b"{}").observation,
        };
        let mut current = make_step_result(200, b"{}");
        current.copies = vec![
            answered(200),
            CopyResult { outcome: StepOutcome::TransportError { error: "closed".into(), transport_reason: None, transport_phase: None }, observation: None },
            answered(404),
            answered(200),
        ];
        let statuses = ObservationSelector::Copies(Box::new(ObservationSelector::Status));
        assert_eq!(
            resolve_observation_selector(&statuses, &make_ctx(&current)),
            SelectedValue::Present(serde_json::json!([200, null, 404, 200]))
        );
        let count = |comparison| OracleDecl {
            id: "single-use".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(statuses.clone()),
            when_condition: None,
            expect: Some(ExpectCondition::Count {
                condition: Box::new(ExpectCondition::Equals(Expected::Literal(Value::from(200)))),
                comparison,
            }),
            record_reference: None,
        };
        let evaluation = evaluate_check(&count(CountComparison::AtMost(1)), &make_ctx(&current));
        assert_eq!(evaluation.verdict, Verdict::Fail { category: ViolationCategory::Assertion });
        assert_eq!(evaluation.observed, Some(SelectedValue::Present(Value::from(2))));
        assert_eq!(evaluate_oracle(&count(CountComparison::Equals(2)), &make_ctx(&current)), Verdict::Pass);
        assert_eq!(evaluate_oracle(&count(CountComparison::AtLeast(3)), &make_ctx(&current)), Verdict::Fail { category: ViolationCategory::Assertion });
        let per_copy = OracleDecl {
            id: "ok".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(ObservationSelector::Status),
            when_condition: None,
            expect: Some(ExpectCondition::Equals(Expected::Literal(Value::from(200)))),
            record_reference: None,
        };
        let evaluation = evaluate_check(&per_copy, &make_ctx(&current));
        assert_eq!((evaluation.verdict, evaluation.element), (Verdict::Fail { category: ViolationCategory::Assertion }, Some(2)));
    }

    #[test]
    fn test_assert_equals_fail() {
        let step = make_step_result(200, br#"{"value": "wrong"}"#);
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "eq".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(ObservationSelector::Body(vec!["value".into()])),
            when_condition: None,
            expect: Some(ExpectCondition::Equals(Expected::Literal(Value::String("expected".into())))),
            record_reference: None,
        };
        assert!(matches!(
            evaluate_oracle(&oracle, &ctx),
            Verdict::Fail { .. }
        ));
    }

    #[test]
    fn test_assert_exists_pass() {
        let step = make_step_result(200, br#"{"value": "present"}"#);
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "ex".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(ObservationSelector::Body(vec!["value".into()])),
            when_condition: None,
            expect: Some(ExpectCondition::Exists),
            record_reference: None,
        };
        assert_eq!(evaluate_oracle(&oracle, &ctx), Verdict::Pass);
    }

    #[test]
    fn test_assert_absent_fail_on_present() {
        let step = make_step_result(200, br#"{"value": "present"}"#);
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "abs".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(ObservationSelector::Body(vec!["value".into()])),
            when_condition: None,
            expect: Some(ExpectCondition::Absent),
            record_reference: None,
        };
        assert!(matches!(
            evaluate_oracle(&oracle, &ctx),
            Verdict::Fail { .. }
        ));
    }

    #[test]
    fn test_record_absent_pass_on_404() {
        let step = make_step_result(404, br#"{"error":"not found"}"#);
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "ra".into(),
            oracle_type: OracleType::RecordAbsent,
            kind: Some(crate::experiment::types::OracleKind::Security),
            setup: false,
            select: None,
            when_condition: None,
            expect: None,
            record_reference: None,
        };
        assert_eq!(evaluate_oracle(&oracle, &ctx), Verdict::Pass);
    }

    #[test]
    fn test_record_absent_fail_on_200() {
        let step = make_step_result(200, br#"{"reference":"abc"}"#);
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "ra".into(),
            oracle_type: OracleType::RecordAbsent,
            kind: Some(crate::experiment::types::OracleKind::Security),
            setup: false,
            select: None,
            when_condition: None,
            expect: None,
            record_reference: None,
        };
        assert!(matches!(
            evaluate_oracle(&oracle, &ctx),
            Verdict::Fail { .. }
        ));
    }

    #[test]
    fn test_assert_skipped_when_false() {
        let step = make_step_result(200, br#"{"value": "x"}"#);
        let ctx = make_ctx(&step);
        let oracle = OracleDecl {
            id: "skip".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(ObservationSelector::Body(vec!["value".into()])),
            when_condition: Some(WhenCondition {
                select: ObservationSelector::Status,
                equals: Value::Number(201.into()),
            }),
            expect: Some(ExpectCondition::Exists),
            record_reference: None,
        };
        assert_eq!(evaluate_oracle(&oracle, &ctx), Verdict::Skipped);
    }

    fn assertion(expect: ExpectCondition) -> OracleDecl {
        OracleDecl {
            id: "assertion".into(),
            oracle_type: OracleType::Assert,
            kind: None,
            setup: false,
            select: Some(ObservationSelector::Body(vec!["value".into()])),
            when_condition: None,
            expect: Some(expect),
            record_reference: None,
        }
    }

    #[test]
    fn unavailable_responses_cannot_pass_or_fail_an_assertion() {
        let mut no_response = make_step_result(200, b"{}");
        no_response.outcome = StepOutcome::TransportError {
            error: "unavailable".into(),
            transport_reason: None,
            transport_phase: None,
        };
        no_response.observation = None;
        let mut truncated = make_step_result(200, b"{}");
        let Some(StepObservation::Http(response)) = &mut truncated.observation else {
            panic!("expected an HTTP observation");
        };
        response.truncated = true;
        let invalid_json = make_step_result(200, b"incomplete");
        for step in [&no_response, &truncated, &invalid_json] {
            for expect in [
                ExpectCondition::Absent,
                ExpectCondition::Equals(Expected::Literal(Value::Null)),
            ] {
                assert_eq!(
                    evaluate_oracle(&assertion(expect), &make_ctx(step)),
                    Verdict::Inconclusive
                );
            }
        }
    }

    #[test]
    fn null_is_present_and_distinct_from_missing() {
        let present = make_step_result(200, br#"{"value":null}"#);
        let missing = make_step_result(200, b"{}");
        let fail = Verdict::Fail {
            category: ViolationCategory::Assertion,
        };
        for (expect, present_verdict, missing_verdict) in [
            (ExpectCondition::Exists, Verdict::Pass, fail.clone()),
            (ExpectCondition::Absent, fail.clone(), Verdict::Pass),
            (
                ExpectCondition::Equals(Expected::Literal(Value::Null)),
                Verdict::Pass,
                fail.clone(),
            ),
            (
                ExpectCondition::OneOf(vec![Expected::Literal(Value::Null)]),
                Verdict::Pass,
                fail,
            ),
        ] {
            let oracle = assertion(expect);
            assert_eq!(
                evaluate_oracle(&oracle, &make_ctx(&present)),
                present_verdict
            );
            assert_eq!(
                evaluate_oracle(&oracle, &make_ctx(&missing)),
                missing_verdict
            );
        }
    }

    #[test]
    fn resolves_when_against_previous_response_and_distinguishes_inconclusive() {
        let step = make_step_result(200, br#"{"value":null}"#);
        let mut prior = make_step_result(201, b"{}");
        prior.step_id = "creation".into();
        let mut oracle = assertion(ExpectCondition::Exists);
        oracle.when_condition = Some(WhenCondition {
            select: ObservationSelector::Step {
                step_id: "creation".into(),
                selector: Box::new(ObservationSelector::Status),
            },
            equals: Value::from(201),
        });
        let evaluate_with = |previous_steps| {
            evaluate_oracle(
                &oracle,
                &OracleContext {
                    previous_steps,
                    ..make_ctx(&step)
                },
            )
        };
        assert_eq!(evaluate_with(std::slice::from_ref(&prior)), Verdict::Pass);
        let mut nonmatching = make_step_result(200, b"{}");
        nonmatching.step_id = "creation".into();
        assert_eq!(
            evaluate_with(std::slice::from_ref(&nonmatching)),
            Verdict::Skipped
        );
        assert_eq!(evaluate_with(&[]), Verdict::Inconclusive);
    }

    #[test]
    fn keeps_explicit_null_in_yaml_expectations() {
        let explicit: crate::config::RawExpectBlock = serde_yaml::from_str("equals: null").unwrap();
        let omitted: crate::config::RawExpectBlock = serde_yaml::from_str("exists: true").unwrap();
        assert_eq!(explicit.equals, Some(Value::Null));
        assert_eq!(omitted.equals, None);
    }
}
