use crate::evaluation::{OracleEvaluation, Verdict};
use crate::execution::runner::{StepOutcome, StepResult};

pub(crate) fn http_refuses(result: &StepResult) -> OracleEvaluation {
    use crate::evaluation::ViolationCategory::*;
    let evaluation = body_handled(result);
    let status = match (&result.outcome, result.observation.as_ref().and_then(|observation| observation.status())) {
        (StepOutcome::Completed, Some(status)) => status,
        _ => return evaluation,
    };
    if !matches!(evaluation.verdict, Verdict::Pass) || (400..500).contains(&status) {
        return evaluation;
    }
    OracleEvaluation { verdict: Verdict::Fail { category: Assertion }, ..evaluation }
}

pub(crate) fn body_handled(result: &StepResult) -> OracleEvaluation {
    use crate::adapters::http::transport::TransportReason;
    use crate::observation::SelectedValue;
    let evaluation = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    match (&result.outcome, result.observation.as_ref().and_then(|observation| observation.status())) {
        (StepOutcome::Completed, Some(status)) if (500..600).contains(&status) => {
            evaluation(Verdict::Fail { category: crate::evaluation::ViolationCategory::ServerError }, format!("HTTP {status}"))
        }
        (StepOutcome::Completed, Some(status)) => evaluation(Verdict::Pass, format!("HTTP {status}")),
        (StepOutcome::TransportError { transport_reason: Some(TransportReason::Timeout), .. }, _) => evaluation(
            Verdict::Fail { category: crate::evaluation::ViolationCategory::Unresponsive },
            "no answer before the timeout".into(),
        ),
        (StepOutcome::TransportError { transport_reason: Some(TransportReason::ConnectionClosed | TransportReason::Reset), .. }, _) => {
            evaluation(
                Verdict::Fail { category: crate::evaluation::ViolationCategory::Unresponsive },
                "closed the connection without an answer".into(),
            )
        }
        _ => OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None },
    }
}

pub(crate) fn wire_handled(result: &StepResult) -> OracleEvaluation {
    use crate::adapters::http::transport::TransportReason;
    use crate::observation::SelectedValue;
    let evaluation = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    match (&result.outcome, result.observation.as_ref().and_then(|observation| observation.status())) {
        (StepOutcome::Completed, Some(status)) if (500..600).contains(&status) => evaluation(
            Verdict::Fail { category: crate::evaluation::ViolationCategory::ServerError },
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
            Verdict::Fail { category: crate::evaluation::ViolationCategory::Unresponsive },
            "no answer and no close before the timeout".into(),
        ),
        (StepOutcome::TransportError { error, .. }, _) => evaluation(Verdict::Inconclusive, error.clone()),
        _ => OracleEvaluation { verdict: Verdict::Inconclusive, observed: None, reason: None, schema_location: None, element: None },
    }
}

#[cfg(test)]
mod tests {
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
