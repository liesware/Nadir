use crate::execution::runner::CaseResult;

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct CaseSignature {
    pub steps: Vec<StepSignature>,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct StepSignature {
    pub step_id: String,
    pub outcome_kind: String,
    pub status: Option<u16>,
    pub verdicts: Vec<(String, String)>,
}

pub fn build_case_signature(case: &CaseResult) -> CaseSignature {
    let steps: Vec<StepSignature> = case
        .step_results
        .iter()
        .map(|sr| {
            let outcome_kind = match sr.outcome {
                crate::execution::runner::StepOutcome::Completed => "completed",
                crate::execution::runner::StepOutcome::DeadlineExpired => "deadline_expired",
                crate::execution::runner::StepOutcome::Skipped { .. }
                | crate::execution::runner::StepOutcome::SkippedPendingRefusal { .. } => "skipped",
                crate::execution::runner::StepOutcome::SkippedAfterRefusal { .. } => "skipped_after_refusal",
                crate::execution::runner::StepOutcome::TransportError { .. } => {
                    "transport_error"
                }
                crate::execution::runner::StepOutcome::InputError { .. } => "input_error",
                crate::execution::runner::StepOutcome::ExtractionError { .. } => {
                    "extraction_error"
                }
            }
            .to_string();

            let status = sr.observation.as_ref().and_then(|observation| observation.http_status());

            let verdicts = Vec::new();

            StepSignature {
                step_id: sr.step_id.clone(),
                outcome_kind,
                status,
                verdicts,
            }
        })
        .collect();

    CaseSignature { steps }
}

pub fn merge_verdicts(
    sig: &mut CaseSignature,
    step_id: &str,
    oracle_id: &str,
    verdict_kind: &str,
) {
    if let Some(step_sig) = sig.steps.iter_mut().find(|s| s.step_id == step_id) {
        step_sig
            .verdicts
            .push((oracle_id.to_string(), verdict_kind.to_string()));
    }
}

#[derive(Debug, Default)]
pub struct SignatureFeedback {
    last_sig: Option<CaseSignature>,
}

impl SignatureFeedback {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_novel(&self, case: &CaseResult) -> bool {
        let sig = build_case_signature(case);
        self.last_sig.as_ref().is_none_or(|old| *old != sig)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::http::transport::HttpObservation;
    use crate::execution::runner::{StepOutcome, StepResult};
    use std::collections::HashMap;

    #[test]
    fn test_signature_deterministic() {
        let step1 = StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "login".into(),
            outcome: StepOutcome::Completed,
            observation: Some(crate::observation::StepObservation::Http(HttpObservation {
                status: 200,
                headers: vec![],
                body: b"{\"token\":\"abc\"}".to_vec(),
                truncated: false,
            })),
            extracted_outputs: HashMap::new(),
            sensitive_response: false,
            copies: Vec::new(),
        };

        let case = CaseResult {
            case_id: "case-1".into(),
            step_results: vec![step1],
            was_executed: true,
            requests_sent: 0,
        };

        let sig1 = build_case_signature(&case);
        let sig2 = build_case_signature(&case);
        assert_eq!(sig1, sig2, "signature should be deterministic");
    }

    #[test]
    fn test_signature_differs_on_status() {
        let step_ok = StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "login".into(),
            outcome: StepOutcome::Completed,
            observation: Some(crate::observation::StepObservation::Http(HttpObservation {
                status: 200,
                headers: vec![],
                body: vec![],
                truncated: false,
            })),
            extracted_outputs: HashMap::new(),
            sensitive_response: false,
            copies: Vec::new(),
        };

        let step_err = StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "login".into(),
            outcome: StepOutcome::Completed,
            observation: Some(crate::observation::StepObservation::Http(HttpObservation {
                status: 401,
                headers: vec![],
                body: vec![],
                truncated: false,
            })),
            extracted_outputs: HashMap::new(),
            sensitive_response: false,
            copies: Vec::new(),
        };

        let sig_ok = build_case_signature(&CaseResult {
            case_id: "ok".into(),
            step_results: vec![step_ok],
            was_executed: true,
            requests_sent: 0,
        });
        let sig_err = build_case_signature(&CaseResult {
            case_id: "err".into(),
            step_results: vec![step_err],
            was_executed: true,
            requests_sent: 0,
        });

        assert_ne!(sig_ok, sig_err, "different status codes should differ");
    }

    #[test]
    fn test_signature_excludes_body() {
        let step_a = StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "s1".into(),
            outcome: StepOutcome::Completed,
            observation: Some(crate::observation::StepObservation::Http(HttpObservation {
                status: 200,
                headers: vec![],
                body: b"body-A".to_vec(),
                truncated: false,
            })),
            extracted_outputs: HashMap::new(),
            sensitive_response: false,
            copies: Vec::new(),
        };
        let step_b = StepResult {
            request_diagnostic: None,
            readiness_failure: None,
            step_id: "s1".into(),
            outcome: StepOutcome::Completed,
            observation: Some(crate::observation::StepObservation::Http(HttpObservation {
                status: 200,
                headers: vec![],
                body: b"different-body".to_vec(),
                truncated: false,
            })),
            extracted_outputs: HashMap::new(),
            sensitive_response: false,
            copies: Vec::new(),
        };

        let sig_a = build_case_signature(&CaseResult {
            case_id: "a".into(),
            step_results: vec![step_a],
            was_executed: true,
            requests_sent: 0,
        });
        let sig_b = build_case_signature(&CaseResult {
            case_id: "b".into(),
            step_results: vec![step_b],
            was_executed: true,
            requests_sent: 0,
        });

        assert_eq!(sig_a, sig_b, "signature should exclude body content");
    }
}
