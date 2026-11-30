use crate::evaluation::Verdict;
use crate::execution::runner::CaseResult;
use crate::target::ProcessStatus;

#[derive(Debug, Clone)]
pub enum Objective {
    OracleFailure {
        step_id: String,
        oracle_id: String,
        verdict: Verdict,
    },
    ProcessExit {
        exit_code: Option<i32>,
        signal: Option<i32>,
    },
}

pub fn check_oracle_objectives(
    case: &CaseResult,
    experiment: &crate::experiment::types::Experiment,
) -> Vec<Objective> {
    let mut objectives = Vec::new();

    for step in &experiment.steps {
        let step_result = match case.step_results.iter().find(|sr| sr.step_id == step.id) {
            Some(sr) => sr,
            None => continue,
        };

        for oracle in &step.oracles {
            use crate::evaluation::{evaluate_oracle, OracleContext};

            let ctx = OracleContext {
                current_step: step_result,
                previous_steps: &[],
                case_id: &case.case_id,
                step_outputs: &std::collections::HashMap::new(),
                operation_id: &step.operation_key,
                declared_statuses: &step.declared_statuses,
                schema_cache: &std::collections::HashMap::new(),
            };

            let verdict = evaluate_oracle(oracle, &ctx);

            if matches!(verdict, Verdict::Fail { .. }) {
                objectives.push(Objective::OracleFailure {
                    step_id: step.id.clone(),
                    oracle_id: oracle.id.clone(),
                    verdict,
                });
            }
        }
    }

    objectives
}

pub fn check_crash_objective(status: &ProcessStatus) -> Option<Objective> {
    match status {
        ProcessStatus::Exited { code, signal } => {
            if code.is_none_or(|c| c != 0) || signal.is_some() {
                Some(Objective::ProcessExit {
                    exit_code: *code,
                    signal: *signal,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crash_objective_on_nonzero_exit() {
        let status = ProcessStatus::Exited {
            code: Some(1),
            signal: None,
        };
        let obj = check_crash_objective(&status);
        assert!(obj.is_some());
        match obj.unwrap() {
            Objective::ProcessExit {
                exit_code,
                signal,
            } => {
                assert_eq!(exit_code, Some(1));
                assert_eq!(signal, None);
            }
            _ => panic!("expected ProcessExit"),
        }
    }

    #[test]
    fn test_no_crash_on_zero_exit() {
        let status = ProcessStatus::Exited {
            code: Some(0),
            signal: None,
        };
        let obj = check_crash_objective(&status);
        assert!(obj.is_none());
    }

    #[test]
    fn test_crash_objective_on_signal() {
        let status = ProcessStatus::Exited {
            code: None,
            signal: Some(9),
        };
        let obj = check_crash_objective(&status);
        assert!(obj.is_some());
    }
}
