pub mod cli;
pub(crate) mod file;
pub(crate) mod files;
pub mod http;
pub mod http_raw;
pub(crate) mod registry;

use serde_json::Value;

use crate::execution::runner::{RunError, StepOutcome};
use crate::experiment::types::{Binding, JsonExample, ReplacementValue, Step};
use crate::inspect::{RequestInspector, RequestTemplate};
use crate::observation::StepObservation;

pub(crate) struct StepInput<'a> {
    pub deadline: crate::execution::deadline::Deadline,
    pub bindings: &'a [Binding],
    pub authorization: Option<Value>,
    pub replacements: &'a [(String, ReplacementValue)],
    pub json_example: Option<&'a JsonExample>,
    pub inspection: Option<Inspection<'a>>,
    pub breakage: Option<Breakage<'a>>,
    pub target_dir: Option<&'a std::path::Path>,
}

#[derive(Clone, Copy)]
pub(crate) enum Breakage<'a> {
    Request(http_raw::Malformation),
    EnvFile(&'a cli::envbreak::PreparedCase<'a>),
}

pub(crate) struct Inspection<'a> {
    pub inspector: &'a mut (dyn RequestInspector + 'static),
    pub secrets: Vec<String>,
}

pub(crate) struct AdapterExecution {
    pub result: Result<StepObservation, StepOutcome>,
    pub requests_sent: u32,
    pub request_diagnostic: Option<crate::execution::diagnostic::RequestDiagnostic>,
    pub readiness_failure: Option<crate::adapters::http::transport::ReadinessFailure>,
    pub sent: Option<crate::observation::SentRequest>,
}

impl AdapterExecution {
    pub(crate) fn deadline_expired() -> Self {
        Self {
            result: Err(StepOutcome::DeadlineExpired),
            requests_sent: 0,
            request_diagnostic: None,
            readiness_failure: None,
            sent: None,
        }
    }

    pub(crate) fn input_error(error: String) -> Self {
        Self {
            result: Err(StepOutcome::InputError { error }),
            requests_sent: 0,
            request_diagnostic: None,
            readiness_failure: None,
            sent: None,
        }
    }
}

pub(crate) trait StepProtocol {
    fn execute(&mut self, step: &Step, input: StepInput<'_>) -> Result<AdapterExecution, RunError>;

    fn execute_together(&mut self, items: Vec<(&Step, StepInput<'_>)>) -> Result<Vec<AdapterExecution>, RunError> {
        let step = items.first().map_or("", |(step, _)| step.id.as_str());
        Err(RunError::Infrastructure(format!("step '{step}': this protocol cannot send requests at the same time")))
    }

    fn accepts_authorization(&self, value: &str) -> bool;
    fn baseline_value(&self, step: &Step, selector: &str) -> Option<ReplacementValue>;
    fn accepts_variant(&self, step: &Step, selector: &str, value: &ReplacementValue) -> bool;
    fn contract_fingerprint(&self) -> Option<[u8; 32]>;

    fn request_template(&self, _step: &Step) -> Option<RequestTemplate> {
        None
    }
}
