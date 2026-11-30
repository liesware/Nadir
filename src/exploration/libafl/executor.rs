use crate::execution::runner::{CaseResult, WorkflowRunner};
use crate::experiment::types::Experiment;
use crate::mutation::PartDescriptor;
use crate::target::ProcessMonitor;

pub struct NadirExecutor<'a> {
    pub runner: &'a mut WorkflowRunner,
    pub experiment: &'a Experiment,
    pub descriptors: &'a [PartDescriptor],
    pub monitor: Option<&'a mut dyn ProcessMonitor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NadirExitKind {
    Ok,
    Crash,
    Timeout,
}

impl<'a> NadirExecutor<'a> {
    pub fn run_target(
        &mut self,
        replacements: &[(String, crate::experiment::types::ReplacementValue)],
    ) -> (CaseResult, NadirExitKind) {
        let result = match self.runner.execute_case(replacements) {
            Ok(r) => r,
            Err(_e) => {
                return (
                    CaseResult {
                        case_id: String::new(),
                        step_results: Vec::new(),
                        was_executed: false,
                        requests_sent: 0,
                    },
                    NadirExitKind::Crash,
                );
            }
        };

        let exit_kind = if let Some(ref mut monitor) = self.monitor {
            match monitor.status() {
                crate::target::ProcessStatus::Exited {
                    code: Some(c), ..
                } if c != 0 => NadirExitKind::Crash,
                crate::target::ProcessStatus::Exited {
                    signal: Some(_), ..
                } => NadirExitKind::Crash,
                _ => {
                    let has_timeout = result.step_results.iter().any(|sr| {
                        matches!(
                            sr.outcome,
                            crate::execution::runner::StepOutcome::TransportError { .. }
                        )
                    });
                    if has_timeout {
                        NadirExitKind::Timeout
                    } else {
                        NadirExitKind::Ok
                    }
                }
            }
        } else {
            NadirExitKind::Ok
        };

        (result, exit_kind)
    }

    pub fn run_baseline(&mut self) -> (CaseResult, NadirExitKind) {
        let result = match self.runner.execute_baseline() {
            Ok(r) => r,
            Err(_) => {
                return (
                    CaseResult {
                        case_id: String::new(),
                        step_results: Vec::new(),
                        was_executed: false,
                        requests_sent: 0,
                    },
                    NadirExitKind::Crash,
                );
            }
        };
        (result, NadirExitKind::Ok)
    }
}
