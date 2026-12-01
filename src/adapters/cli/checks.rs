use crate::adapters::cli::envbreak::CaseEvidence as EnvFileEvidence;
use crate::adapters::cli::{CliObservation, ProcessDiagnostic};
use crate::evaluation::{OracleEvaluation, Verdict};
use crate::execution::runner::StepResult;
use crate::observation::{SelectedValue, StepObservation};

const ECHO_MARKER: &str = "nadir";

pub(crate) fn process_diagnostic_verdict(run: &CliObservation) -> Option<OracleEvaluation> {
    let diagnosis = run.exit_diagnostic()?;
    let (verdict, reason) = match diagnosis {
        ProcessDiagnostic::Signaled { .. } => (
            Verdict::Fail { category: crate::evaluation::ViolationCategory::Crash },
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

pub(crate) fn file_handled(result: &StepResult) -> OracleEvaluation {
    use crate::evaluation::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(run) = result.observation.as_ref().and_then(StepObservation::as_cli) else {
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

pub(crate) fn file_refuses(result: &StepResult) -> OracleEvaluation {
    use crate::evaluation::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(run) = result.observation.as_ref().and_then(StepObservation::as_cli) else {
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

pub(crate) fn startup_refuses(result: &StepResult, variable: &str, value: &str) -> OracleEvaluation {
    use crate::evaluation::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(run) = result.observation.as_ref().and_then(StepObservation::as_cli) else {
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

pub(crate) fn envfile_refuses(
    result: &StepResult,
    evidence: EnvFileEvidence<'_>,
) -> OracleEvaluation {
    use crate::adapters::cli::envbreak::Location;
    use crate::evaluation::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(run) = result.observation.as_ref().and_then(StepObservation::as_cli) else {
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

pub(crate) fn startup_defaults(result: &StepResult, variable: &str) -> OracleEvaluation {
    use crate::evaluation::ViolationCategory::*;
    let verdict = |verdict, observed: String| OracleEvaluation {
        verdict,
        observed: Some(SelectedValue::Present(serde_json::Value::String(observed))),
        reason: None,
        schema_location: None,
        element: None,
    };
    let Some(run) = result.observation.as_ref().and_then(StepObservation::as_cli) else {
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

#[cfg(test)]
mod tests {
    use super::{CliObservation, ProcessDiagnostic, StepObservation};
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

}
