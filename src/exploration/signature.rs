use serde_json::Value;

use crate::evaluation::case::EvaluatedCase;
use crate::evaluation::Verdict;
use crate::execution::runner::{StepOutcome, StepResult};
use crate::observation::StepObservation;

const ERROR_TEXT_LIMIT: usize = 80;
const ERROR_CLASS_LIMIT: usize = 200;
const ERROR_ARRAY_LIMIT: usize = 8;

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct CaseSignature {
    pub steps: Vec<StepSignature>,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct StepSignature {
    pub step_id: String,
    pub outcome: &'static str,
    pub status: Option<u16>,
    pub copies: Vec<Option<u16>>,
    pub verdicts: Vec<(String, &'static str)>,
    pub error_class: Option<String>,
}

pub(crate) fn case_signature(case: &EvaluatedCase) -> CaseSignature {
    let steps = case
        .execution
        .step_results
        .iter()
        .zip(case.checks.iter().map(Some).chain(std::iter::repeat(None)))
        .map(|(step, checks)| StepSignature {
            step_id: step.step_id.clone(),
            outcome: outcome_kind(&step.outcome),
            status: status(step.observation.as_ref()),
            copies: step.copies.iter().map(|copy| status(copy.observation.as_ref())).collect(),
            verdicts: checks
                .into_iter()
                .flatten()
                .map(|check| (check.oracle.id.clone(), verdict_kind(&check.evaluation.verdict)))
                .collect(),
            error_class: error_class(step),
        })
        .collect();
    CaseSignature { steps }
}

pub(crate) fn outcome_kind(outcome: &StepOutcome) -> &'static str {
    match outcome {
        StepOutcome::Completed => "completed",
        StepOutcome::DeadlineExpired => "deadline_expired",
        StepOutcome::Skipped { .. } | StepOutcome::SkippedPendingRefusal { .. } => "skipped",
        StepOutcome::SkippedAfterRefusal { .. } => "skipped_after_refusal",
        StepOutcome::TransportError { .. } => "transport_error",
        StepOutcome::InputError { .. } => "input_error",
        StepOutcome::ExtractionError { .. } => "extraction_error",
    }
}

fn status(observation: Option<&StepObservation>) -> Option<u16> {
    observation.and_then(StepObservation::status)
}

fn verdict_kind(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Pass => "pass",
        Verdict::Fail { .. } => "fail",
        Verdict::Skipped => "skipped",
        Verdict::Inconclusive => "inconclusive",
    }
}

fn error_class(step: &StepResult) -> Option<String> {
    let body = step.observation.as_ref()?.error_payload()?;
    let mut class = normalized(&body).to_string();
    if class.len() > ERROR_CLASS_LIMIT {
        let mut end = ERROR_CLASS_LIMIT;
        while !class.is_char_boundary(end) {
            end -= 1;
        }
        class.truncate(end);
    }
    Some(class)
}

fn normalized(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(map.iter().map(|(key, value)| (key.clone(), normalized(value))).collect()),
        Value::Array(items) => Value::Array(items.iter().take(ERROR_ARRAY_LIMIT).map(normalized).collect()),
        Value::String(text) if text.chars().count() <= ERROR_TEXT_LIMIT => {
            Value::String(text.chars().map(|character| if character.is_ascii_digit() { '0' } else { character }).collect())
        }
        Value::String(_) => Value::String(String::new()),
        Value::Number(_) => Value::from(0),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::http::transport::HttpObservation;

    fn answered(status: u16, body: &str) -> StepResult {
        StepResult {
            step_id: "encrypt".into(),
            outcome: StepOutcome::Completed,
            observation: Some(StepObservation::Http(HttpObservation {
                status,
                headers: Vec::new(),
                body: body.as_bytes().to_vec(),
                truncated: false,
            })),
            request_diagnostic: None,
            readiness_failure: None,
            extracted_outputs: Default::default(),
            sensitive_response: false,
            copies: Vec::new(),
        }
    }

    #[test]
    fn the_error_class_keeps_short_messages_and_drops_digits_and_echoes() {
        let class = |body: &str| error_class(&answered(400, body));
        assert_eq!(class(r#"{"error":"plaintext length 17 is not 16"}"#), class(r#"{"error":"plaintext length 15 is not 16"}"#));
        assert_ne!(class(r#"{"error":"plaintext too long"}"#), class(r#"{"error":"invalid character"}"#));
        let echoed = |input: &str| class(&format!(r#"{{"error":"bad","input":"{input}"}}"#));
        assert_eq!(echoed(&"a".repeat(81)), echoed(&"b".repeat(200)));
        assert_eq!(class("not json"), None);
        assert_eq!(error_class(&answered(200, r#"{"error":"x"}"#)), None);
    }
}
