use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use crate::adapters::http::contract::ResolvedContract;
use crate::adapters::http::execution::HttpStepProtocol;
use crate::adapters::http::transport::{FailurePhase, TransportReason};
use crate::adapters::{AdapterExecution, Inspection, StepProtocol, StepInput};
use crate::inspect::{RequestInspector, RequestTemplate};
use crate::evaluation::schema_validator::SchemaValidatorCache;
use crate::experiment::selectors::{OutputSource, Reference};
use crate::experiment::types::{
    ProtocolKind, Binding, BindingValue, CompositePart, ExampleAction, ExampleCase, Experiment, JsonExample, ReplacementValue, Step,
};
use crate::observation::StepObservation;

struct CaseContext<'a> {
    case_id: String,
    runtime: &'a RuntimeInputs,
}

struct RuntimeInputs {
    environment: HashMap<String, Result<String, std::env::VarError>>,
    target_port: Option<u16>,
}

struct PublishedOutput {
    value: Value,
    sensitive: bool,
}

type StepOutputs = HashMap<String, HashMap<String, PublishedOutput>>;

#[derive(Debug)]
pub struct CaseResult {
    pub case_id: String,
    pub step_results: Vec<StepResult>,
    pub was_executed: bool,
    pub requests_sent: u32,
}

impl CaseResult {
    pub(crate) fn last_observed_step(&self) -> Option<&str> {
        self.step_results.iter().rfind(|step| {
            step.observation.as_ref().and_then(StepObservation::as_http).is_some()
        }).or_else(|| self.step_results.last()).map(|step| step.step_id.as_str())
    }
}

pub(crate) struct CaseLocation {
    pub case_id: String,
    pub step_id: String,
}

impl CaseLocation {
    pub(crate) fn process_exit(&self, exit: &crate::target::launch::TargetExit) -> crate::artifacts::ProcessExitDiagnostic {
        crate::artifacts::ProcessExitDiagnostic {
            step_id: self.step_id.clone(),
            exit_code: exit.code,
            signal: exit.signal,
        }
    }
}
#[derive(Debug, Clone, Copy, Default)]
pub struct ExecutionTotals {
    pub cases_executed: u64,
    pub requests_sent: u64,
}

#[derive(Debug)]
pub struct StepResult {
    pub step_id: String,
    pub outcome: StepOutcome,
    pub observation: Option<StepObservation>,
    pub request_diagnostic: Option<crate::execution::diagnostic::RequestDiagnostic>,
    pub readiness_failure: Option<crate::adapters::http::transport::ReadinessFailure>,
    pub extracted_outputs: HashMap<String, Value>,
    pub sensitive_response: bool,
    pub copies: Vec<CopyResult>,
}

impl StepResult {
    fn without_response(step: &Step, outcome: StepOutcome) -> Self {
        Self {
            step_id: step.id.clone(),
            outcome,
            observation: None,
            request_diagnostic: None,
            readiness_failure: None,
            extracted_outputs: HashMap::new(),
            sensitive_response: false,
            copies: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CopyResult {
    pub outcome: StepOutcome,
    pub observation: Option<StepObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    DeadlineExpired,
    Completed,
    Skipped { reason: String },
    SkippedPendingRefusal { reason: String, producer_id: String },
    SkippedAfterRefusal { reason: String },
    TransportError {
        error: String,
        transport_reason: Option<TransportReason>,
        transport_phase: Option<FailurePhase>,
    },
    InputError { error: String },
    ExtractionError { error: String },
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("DeadlineExpired before the baseline was sent")]
    DeadlineExpired,
    #[error("transport error: {0}")]
    Transport(#[from] crate::adapters::http::transport::TransportError),
    #[error("input build error: {0}")]
    InputBuild(#[from] crate::adapters::http::request::InputBuildError),
    #[error("missing contract for adapter")]
    MissingContract,
    #[error("infrastructure error: {0}")]
    Infrastructure(String),
    #[error("stopped by the user")]
    StoppedByUser,
    #[error("the target did not restart for the next case")]
    TargetRestart,
}

pub struct WorkflowRunner {
    deadline: super::deadline::Deadline,
    totals: ExecutionTotals,
    experiment: Arc<Experiment>,
    protocols: HashMap<ProtocolKind, Box<dyn StepProtocol>>,
    runtime: RuntimeInputs,
    hidden_values: Vec<String>,
    short_hidden: Vec<String>,
    target: Option<crate::target::launch::TargetSession>,
    target_failure: Option<String>,
    pub(crate) last_case: Option<CaseLocation>,
    pub(crate) exits_between_cases: Vec<(String, crate::artifacts::ProcessExitDiagnostic)>,
    pub(crate) schema_cache: Arc<SchemaValidatorCache>,
    inspector: Option<Box<dyn RequestInspector>>,
}

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error(transparent)]
    Schema(#[from] crate::evaluation::schema_validator::SchemaPreparationError),
    #[error("target.coverage is unavailable in this release")]
    CoverageUnavailable,
    #[error("an HTTP protocol configuration is required")]
    NoHttpProtocol,
    #[error("invalid HTTP base URL")]
    InvalidBaseUrl,
    #[error("the HTTP client rejected the base URL")]
    HttpClient(#[source] crate::adapters::http::transport::TransportError),
    #[error(
        "step '{step_id}': missing or invalid environment variable '{name}' \
         (set it, for example `export {name}=...`, or give a default with ${{env.{name}:-value}})"
    )]
    Environment { step_id: String, name: String },
    #[error("step '{step_id}': cannot determine the port for ${{target.port}}")]
    TargetPort { step_id: String },
    #[error("{source} (concurrent copy {copy})")]
    ConcurrentCopy { copy: usize, source: Box<PrepareError> },
}

impl WorkflowRunner {
    pub fn new(
        experiment: Arc<Experiment>,
        contracts: Arc<HashMap<String, ResolvedContract>>,
    ) -> Result<Self, PrepareError> {
        let schema_cache =
            crate::evaluation::schema_validator::build_schema_cache(&experiment, &contracts)?;
        Self::prepare(experiment, contracts, Arc::new(schema_cache))
    }

    pub(crate) fn from_resolved(
        configuration: &crate::config::ResolvedExperiment,
    ) -> Result<Self, PrepareError> {
        Self::prepare(
            configuration.experiment.clone(),
            configuration.contracts.clone(),
            configuration.schema_cache.clone(),
        )
    }

    fn prepare(
        experiment: Arc<Experiment>,
        contracts: Arc<HashMap<String, ResolvedContract>>,
        schema_cache: Arc<SchemaValidatorCache>,
    ) -> Result<Self, PrepareError> {
        Self::check_capabilities(&experiment)?;
        let mut protocols: HashMap<ProtocolKind, Box<dyn StepProtocol>> = HashMap::new();
        let mut target_port = None;
        let uses_http = experiment
            .steps
            .iter()
            .any(|step| matches!(step.protocol, ProtocolKind::Http | ProtocolKind::HttpRaw));
        if experiment.protocols.http.is_some() || uses_http {
            let http = HttpStepProtocol::prepare(&experiment, contracts.clone())?;
            target_port = http.target_port();
            protocols.insert(ProtocolKind::Http, Box::new(http));
            if experiment.steps.iter().any(|step| step.protocol == ProtocolKind::HttpRaw) {
                let raw = crate::adapters::http_raw::HttpRawStepProtocol::prepare(&experiment, contracts)?;
                protocols.insert(ProtocolKind::HttpRaw, Box::new(raw));
            }
        }
        if experiment.protocols.cli.is_some()
            || experiment.steps.iter().any(|step| step.protocol == ProtocolKind::Cli)
        {
            let cli = crate::adapters::cli::CliStepProtocol::prepare(
                experiment.protocols.cli.as_ref().map_or(5000, |c| c.timeout_ms),
            );
            protocols.insert(ProtocolKind::Cli, Box::new(cli));
        }
        Self::with_protocols(experiment, protocols, target_port, schema_cache)
    }

    pub(crate) fn check_capabilities(experiment: &Experiment) -> Result<(), PrepareError> {
        if let Some(target) = &experiment.target {
            if target.coverage.is_some() {
                return Err(PrepareError::CoverageUnavailable);
            }
            if experiment.protocols.http.is_none() {
                return Err(PrepareError::NoHttpProtocol);
            }
        }
        Ok(())
    }

    fn with_protocols(
        experiment: Arc<Experiment>,
        protocols: HashMap<ProtocolKind, Box<dyn StepProtocol>>,
        target_port: Option<u16>,
        schema_cache: Arc<SchemaValidatorCache>,
    ) -> Result<Self, PrepareError> {
        let environment: HashMap<_, _> = std::env::vars_os().collect();
        let read_env = |name: &str| {
            let value = environment
                .get(std::ffi::OsStr::new(name))
                .ok_or(std::env::VarError::NotPresent)?;
            value.to_str().map(str::to_owned)
                .ok_or_else(|| std::env::VarError::NotUnicode(value.clone()))
        };
        let runtime = RuntimeInputs::prepare(&experiment, target_port, read_env)?;
        let references = experiment.env_references();
        let (mut hidden_values, mut short_hidden) = (Vec::new(), Vec::new());
        for name in &experiment.hidden {
            let cli_values = experiment
                .steps
                .iter()
                .filter_map(|step| step.env_config.as_ref()?.get(name))
                .filter(|value| !value.contains("${"))
                .map(String::as_str);
            let raw = read_env(name);
            let reference_values = references.iter().filter(|(known, _)| known == name)
                .filter_map(|(_, fallback)| environment_value(raw.as_deref(), fallback.as_deref()));
            let mut found = false;
            let mut short = false;
            for value in cli_values.chain(reference_values) {
                found = true;
                if value.chars().count() < crate::inspect::MIN_HIDDEN_LEN {
                    short = true;
                } else if !hidden_values.iter().any(|known| known == value) {
                    hidden_values.push(value.to_owned());
                }
            }
            if !found || short {
                short_hidden.push(name.clone());
            }
        }
        for step in &experiment.steps {
            if let Some(Reference::Env { name, default }) = step.auth.as_ref().map(|auth| &auth.bearer) {
                if !protocols.get(&step.protocol).is_some_and(|adapter| {
                    runtime.env_value(name, default.as_deref()).is_some_and(|value| adapter.accepts_authorization(value))
                }) {
                    return Err(PrepareError::Environment { step_id: step.id.clone(), name: name.clone() });
                }
            }
        }
        Ok(Self {
            deadline: super::deadline::Deadline::default(),
            totals: ExecutionTotals::default(),
            experiment,
            protocols,
            runtime,
            hidden_values,
            short_hidden,
            target: None,
            target_failure: None,
            last_case: None,
            exits_between_cases: Vec::new(),
            schema_cache,
            inspector: None,
        })
    }

    pub fn experiment(&self) -> &Experiment {
        &self.experiment
    }

    pub(crate) fn with_run<T>(
        &mut self,
        deadline: super::deadline::Deadline,
        execute: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = std::mem::replace(&mut self.deadline, deadline);
        let previous_totals = std::mem::take(&mut self.totals);
        let result = execute(self);
        self.deadline = previous;
        self.totals = previous_totals;
        result
    }

    pub(crate) fn totals(&self) -> ExecutionTotals {
        self.totals
    }

    pub fn set_inspector(&mut self, inspector: Option<Box<dyn RequestInspector>>) {
        self.inspector = inspector;
    }

    pub fn request_templates(&self) -> Vec<RequestTemplate> {
        self.experiment
            .steps
            .iter()
            .filter(|step| step.print)
            .filter_map(|step| self.protocols.get(&step.protocol)?.request_template(step))
            .collect()
    }

    pub(crate) fn set_target(&mut self, target: crate::target::launch::TargetSession) {
        self.target = Some(target);
    }

    pub(crate) fn take_target(&mut self) -> Option<crate::target::launch::TargetSession> {
        self.target.take()
    }

    pub(crate) fn target_failure(&self) -> Option<&str> {
        self.target_failure.as_deref()
    }

    pub(crate) fn restarts_target_each_case(&self) -> bool {
        self.target.as_ref().is_some_and(crate::target::launch::TargetSession::restarts_each_case)
    }

    pub(crate) fn process_status(&mut self) -> Option<crate::target::ProcessStatus> {
        self.target.as_mut().and_then(crate::target::launch::TargetSession::status)
    }

    pub(crate) fn baseline_value(&self, step: &Step, selector: &str) -> Option<ReplacementValue> {
        self.protocols.get(&step.protocol)?.baseline_value(step, selector)
    }

    pub(crate) fn accepts_variant(&self, step: &Step, selector: &str, value: &ReplacementValue) -> bool {
        self.protocols
            .get(&step.protocol)
            .is_some_and(|adapter| adapter.accepts_variant(step, selector, value))
    }

    pub(crate) fn contract_fingerprint(&self, step_id: &str) -> Option<[u8; 32]> {
        let step = self.experiment.steps.iter().find(|step| step.id == step_id)?;
        self.protocols.get(&step.protocol)?.contract_fingerprint()
    }

    pub(crate) fn endpoint_count(&self) -> usize {
        self.experiment
            .steps
            .iter()
            .filter(|step| matches!(step.protocol, ProtocolKind::Http | ProtocolKind::HttpRaw))
            .map(|step| step.operation_key.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    pub(crate) fn describe_changes(&self, plan: &crate::evaluation::case::ExecutedPlan) -> Vec<String> {
        crate::evaluation::changes::describe(
            self.experiment(),
            plan,
            |step, selector| self.baseline_value(step, selector),
            self.hidden_values(),
        )
    }

    pub(crate) fn hidden_values(&self) -> &[String] {
        &self.hidden_values
    }

    pub(crate) fn short_hidden(&self) -> &[String] {
        &self.short_hidden
    }

    pub fn execute_baseline(&mut self) -> Result<CaseResult, RunError> {
        self.execute_with_scope(&[], None, None, None)
    }

    pub(crate) fn execute_baseline_for_run(&mut self) -> Result<CaseResult, RunError> {
        self.execute_steps(&[], None, None, None)
    }

    pub fn execute_case(
        &mut self,
        plan: &[(String, ReplacementValue)],
    ) -> Result<CaseResult, RunError> {
        self.execute_with_scope(plan, None, None, None)
    }

    pub(crate) fn execute_replacements(
        &mut self,
        step_id: &str,
        replacements: &[(String, crate::experiment::types::ReplacementValue)],
    ) -> Result<CaseResult, RunError> {
        self.execute_with_scope(replacements, Some(step_id), None, None)
    }

    pub(crate) fn execute_variant(
        &mut self,
        step_id: &str,
        selector: &str,
        value: crate::experiment::types::ReplacementValue,
    ) -> Result<CaseResult, RunError> {
        self.execute_with_scope(&[(selector.to_owned(), value)], Some(step_id), None, None)
    }

    pub(crate) fn execute_fuzz_case(
        &mut self,
        case: &crate::mutation::fuzz::FuzzCase,
    ) -> Result<CaseResult, RunError> {
        if let Some(rename) = &case.key_rename {
            self.execute_with_scope(&[], Some(&case.step_id), Some(&rename.action), None)
        } else {
            self.execute_replacements(&case.step_id, &case.replacements)
        }
    }

    pub(crate) fn execute_example(
        &mut self,
        step_id: &str,
        example: &ExampleCase,
    ) -> Result<CaseResult, RunError> {
        match &example.action {
            ExampleAction::Field { path, value } => self.execute_variant(
                step_id, &format!("body.{path}"), ReplacementValue::JsonValue(value.clone()),
            ),
            ExampleAction::Json(action) => self.execute_with_scope(&[], Some(step_id), Some(action), None),
        }
    }

    pub(crate) fn execute_malform(
        &mut self,
        step_id: &str,
        malformation: crate::adapters::http_raw::Malformation,
    ) -> Result<CaseResult, RunError> {
        self.execute_with_scope(&[], Some(step_id), None, Some(crate::adapters::Breakage::Request(malformation)))
    }

    pub(crate) fn execute_envfile<'a>(
        &mut self,
        declaration: crate::adapters::cli::envbreak::DeclaredCase<'a>,
    ) -> Result<(CaseResult, crate::adapters::cli::envbreak::CaseEvidence<'a>), RunError> {
        let prepared = declaration.prepare();
        let evidence = prepared.evidence();
        let result = self.execute_with_scope(
            &[],
            Some(evidence.step_id),
            None,
            Some(crate::adapters::Breakage::EnvFile(&prepared)),
        )?;
        Ok((result, evidence))
    }

    fn execute_with_scope(
        &mut self,
        replacements: &[(String, ReplacementValue)],
        step_id: Option<&str>,
        json_example: Option<&JsonExample>,
        breakage: Option<crate::adapters::Breakage<'_>>,
    ) -> Result<CaseResult, RunError> {
        let result = self.execute_steps(replacements, step_id, json_example, breakage)?;
        if !result.was_executed {
            return Err(RunError::StoppedByUser);
        }
        Ok(result)
    }

    fn execute_steps(
        &mut self,
        replacements: &[(String, ReplacementValue)],
        step_id: Option<&str>,
        json_example: Option<&JsonExample>,
        breakage: Option<crate::adapters::Breakage<'_>>,
    ) -> Result<CaseResult, RunError> {
        let ctx = CaseContext {
            case_id: Uuid::new_v4().to_string(),
            runtime: &self.runtime,
        };
        if let Some(target) = self.target.as_mut() {
            let (exit, restarted) = target.before_case(self.deadline);
            if let (Some(exit), Some(location)) = (exit, &self.last_case) {
                self.exits_between_cases.push((location.case_id.clone(), location.process_exit(&exit)));
            }
            if let Err(error) = restarted {
                self.target_failure = Some(error.to_string());
                return Err(RunError::TargetRestart);
            }
        }
        let experiment = Arc::clone(&self.experiment);
        let changes = CaseChanges { variant_step: step_id, replacements, json_example, breakage };
        let mut requests_sent = 0u32;
        let mut stopped_by_user = false;
        let mut step_results = Vec::new();
        let mut step_outputs = StepOutputs::new();
        let mut resume_at = 0;

        for (index, step) in experiment.steps.iter().enumerate() {
            if index < resume_at {
                continue;
            }
            if self.deadline.expired() {
                step_results.push(StepResult::without_response(step, StepOutcome::DeadlineExpired));
                break;
            }
            if step.concurrency.is_some() {
                let batch = concurrent_batch(&experiment.steps[index..]);
                resume_at = index + batch.len();
                let sent = execute_batch(
                    BatchRun { protocols: &mut self.protocols, totals: &mut self.totals, experiment: &experiment, deadline: self.deadline },
                    batch,
                    &ctx,
                    &changes,
                    &mut step_results,
                    &mut step_outputs,
                )?;
                requests_sent = requests_sent.saturating_add(sent);
                continue;
            }
            if let Some(missing) = check_dependencies(step, &[], &step_outputs) {
                step_results.push(skipped_result(&experiment, &step_results, step, &missing));
                continue;
            }
            let adapter = self.protocols.get_mut(&step.protocol).ok_or_else(|| {
                RunError::Infrastructure(format!("adapter unavailable for step '{}'", step.id))
            })?;
            let inspection = match (&step.debug, self.inspector.as_deref_mut()) {
                (Some(_), Some(inspector)) => Some(Inspection {
                    inspector,
                    secrets: inspection_secrets(&self.hidden_values, &step_outputs),
                }),
                _ => None,
            };
            let (execution, sensitive_response) = match execute_step(step, adapter.as_mut(), &ctx, &changes, &step_outputs, inspection, self.deadline) {
                Ok(execution) => execution,
                Err(RunError::StoppedByUser) => {
                    stopped_by_user = true;
                    break;
                }
                Err(error) => return Err(error),
            };
            requests_sent = requests_sent.saturating_add(execution.requests_sent);
            self.totals.requests_sent += u64::from(execution.requests_sent);
            match execution.result {
                Ok(observation) => {
                    let outputs = extract_step_outputs(step, &observation, execution.sent.as_ref());
                    step_outputs.insert(step.id.clone(), published_outputs(step, &outputs, sensitive_response));
                    step_results.push(StepResult {
                        step_id: step.id.clone(),
                        outcome: StepOutcome::Completed,
                        observation: Some(observation),
                        request_diagnostic: execution.request_diagnostic,
                        readiness_failure: execution.readiness_failure,
                        extracted_outputs: outputs,
                        sensitive_response,
                        copies: Vec::new(),
                    });
                }
                Err(outcome) => {
                    let interrupted = outcome == StepOutcome::DeadlineExpired;
                    step_results.push(StepResult {
                        request_diagnostic: execution.request_diagnostic,
                        readiness_failure: execution.readiness_failure,
                        ..StepResult::without_response(step, outcome)
                    });
                    if interrupted {
                        break;
                    }
                }
            }
        }

        if !stopped_by_user || requests_sent != 0 {
            self.totals.cases_executed += 1;
        }
        let result = CaseResult {
            case_id: ctx.case_id,
            step_results,
            was_executed: !stopped_by_user,
            requests_sent,
        };
        if requests_sent != 0 && self.target.is_some() {
            self.last_case = result.last_observed_step().map(|step| CaseLocation {
                case_id: result.case_id.clone(),
                step_id: step.to_owned(),
            });
        }
        Ok(result)
    }

}

fn uses_sensitive_binding(step: &Step, overrides: &[Binding], step_outputs: &StepOutputs) -> bool {
    step.effective_bindings(overrides)
        .flat_map(|binding| binding.value.references())
        .any(|reference| match reference {
            Reference::StepOutput {
                step_id,
                output_name,
            } => step_outputs
                .get(step_id)
                .and_then(|outputs| outputs.get(output_name))
                .is_some_and(|output| output.sensitive),
            _ => false,
        })
}

fn inspection_secrets(hidden: &[String], step_outputs: &StepOutputs) -> Vec<String> {
    let outputs = step_outputs
        .values()
        .flat_map(HashMap::values)
        .filter(|output| output.sensitive)
        .map(|output| output.value.as_str().map_or_else(|| output.value.to_string(), str::to_owned));
    hidden.iter().cloned().chain(outputs).collect()
}

fn concurrent_batch(steps: &[Step]) -> &[Step] {
    let group = steps.first().and_then(|step| step.concurrency.as_ref()?.group.as_ref());
    let length = match group {
        Some(group) => steps
            .iter()
            .take_while(|step| step.concurrency.as_ref().and_then(|concurrency| concurrency.group.as_ref()) == Some(group))
            .count(),
        None => 1,
    };
    &steps[..length]
}

struct ResolvedInputs {
    bindings: Vec<Binding>,
    authorization: Option<Value>,
    sensitive_response: bool,
}

#[derive(Default)]
struct MemberExecutions {
    executions: Vec<AdapterExecution>,
    sensitive_response: bool,
}

struct PreparedCopy<'s> {
    position: usize,
    step: &'s Step,
    inputs: Result<ResolvedInputs, String>,
}

struct BatchRun<'r> {
    protocols: &'r mut HashMap<ProtocolKind, Box<dyn StepProtocol>>,
    totals: &'r mut ExecutionTotals,
    experiment: &'r Experiment,
    deadline: super::deadline::Deadline,
}

fn execute_batch(
    run: BatchRun<'_>,
    batch: &[Step],
    ctx: &CaseContext<'_>,
    changes: &CaseChanges<'_>,
    step_results: &mut Vec<StepResult>,
    step_outputs: &mut StepOutputs,
) -> Result<u32, RunError> {
    let adapter = run.protocols.get_mut(&batch[0].protocol).ok_or_else(|| {
        RunError::Infrastructure(format!("adapter unavailable for step '{}'", batch[0].id))
    })?;
    let together = execute_together(batch, adapter.as_mut(), ctx, changes, step_outputs, run.deadline)?;
    let mut requests_sent = 0u32;
    for (member, executions) in batch.iter().zip(together) {
        let executions = match executions {
            Ok(executions) => executions,
            Err(missing) => {
                step_results.push(skipped_result(run.experiment, step_results, member, &missing));
                continue;
            }
        };
        let sent: u32 = executions.executions.iter().map(|execution| execution.requests_sent).sum();
        requests_sent = requests_sent.saturating_add(sent);
        run.totals.requests_sent += u64::from(sent);
        let result = copies_result(member, executions).ok_or_else(|| {
            RunError::Infrastructure(format!("step '{}': no copy was prepared", member.id))
        })?;
        step_outputs.insert(member.id.clone(), published_outputs(member, &result.extracted_outputs, result.sensitive_response));
        step_results.push(result);
    }
    Ok(requests_sent)
}

struct CaseChanges<'a> {
    variant_step: Option<&'a str>,
    replacements: &'a [(String, ReplacementValue)],
    json_example: Option<&'a JsonExample>,
    breakage: Option<crate::adapters::Breakage<'a>>,
}

struct StepChanges<'a> {
    replacements: &'a [(String, ReplacementValue)],
    json_example: Option<&'a JsonExample>,
    breakage: Option<crate::adapters::Breakage<'a>>,
}

impl<'a> CaseChanges<'a> {
    fn for_step(&self, step: &Step) -> StepChanges<'a> {
        match self.variant_step.is_none_or(|id| id == step.id) {
            true => StepChanges { replacements: self.replacements, json_example: self.json_example, breakage: self.breakage },
            false => StepChanges { replacements: &[], json_example: None, breakage: None },
        }
    }
}

fn execute_together<'s>(
    batch: &'s [Step],
    adapter: &mut dyn StepProtocol,
    ctx: &CaseContext<'_>,
    changes: &CaseChanges<'_>,
    step_outputs: &StepOutputs,
    deadline: super::deadline::Deadline,
) -> Result<Vec<Result<MemberExecutions, MissingOutput<'s>>>, RunError> {
    let mut copies: Vec<PreparedCopy<'_>> = Vec::new();
    let mut members = Vec::new();
    for (position, member) in batch.iter().enumerate() {
        let mut overrides = member.copy_overrides();
        let shared_missing = overrides.next()
            .and_then(|copy| check_dependencies(member, copy, step_outputs))
            .filter(|missing| overrides.all(|copy| {
                check_dependencies(member, copy, step_outputs).as_ref() == Some(missing)
            }));
        if let Some(missing) = shared_missing {
            members.push(Err(missing));
            continue;
        }
        members.push(Ok(MemberExecutions::default()));
        for copy in member.copy_overrides() {
            copies.push(PreparedCopy { position, step: member, inputs: resolve_inputs(member, copy, ctx, step_outputs) });
        }
    }
    let mut ready = Vec::new();
    let mut failed = Vec::new();
    for (index, copy) in copies.iter().enumerate() {
        match &copy.inputs {
            Ok(inputs) => ready.push((index, copy.position, copy.step, inputs)),
            Err(error) => failed.push((index, copy.position, AdapterExecution::input_error(error.clone()))),
        }
    }
    let items = ready
        .iter()
        .map(|(_, _, member, inputs)| {
            let changes = changes.for_step(member);
            (*member, StepInput {
                deadline,
                bindings: &inputs.bindings,
                authorization: inputs.authorization.clone(),
                replacements: changes.replacements,
                json_example: changes.json_example,
                inspection: None,
                breakage: changes.breakage,
            })
        })
        .collect();
    let executions = adapter.execute_together(items)?;
    let mut by_index: Vec<_> = ready
        .iter()
        .map(|(index, position, _, inputs)| (*index, *position, inputs.sensitive_response))
        .zip(executions)
        .map(|((index, position, sensitive), execution)| (index, position, sensitive, execution))
        .chain(failed.into_iter().map(|(index, position, execution)| (index, position, false, execution)))
        .collect();
    by_index.sort_by_key(|(index, ..)| *index);
    for (_, position, sensitive, execution) in by_index {
        if let Ok(member) = &mut members[position] {
            member.sensitive_response |= sensitive;
            member.executions.push(execution);
        }
    }
    Ok(members)
}

fn copies_result(step: &Step, member: MemberExecutions) -> Option<StepResult> {
    let mut executions = member.executions.into_iter();
    let first = executions.next()?;
    let to_copy = |result: Result<StepObservation, StepOutcome>| match result {
        Ok(observation) => CopyResult { outcome: StepOutcome::Completed, observation: Some(observation) },
        Err(outcome) => CopyResult { outcome, observation: None },
    };
    let head = to_copy(first.result);
    let mut copies = vec![head.clone()];
    copies.extend(executions.map(|execution| to_copy(execution.result)));
    let extracted_outputs = match (copies.len(), &head.observation) {
        (1, Some(observation)) => extract_step_outputs(step, observation, first.sent.as_ref()),
        _ => extract_copy_outputs(step, &copies),
    };
    Some(StepResult {
        step_id: step.id.clone(),
        outcome: head.outcome,
        observation: head.observation,
        request_diagnostic: first.request_diagnostic,
        readiness_failure: None,
        extracted_outputs,
        sensitive_response: member.sensitive_response,
        copies: if copies.len() > 1 { copies } else { Vec::new() },
    })
}

fn extract_copy_outputs(step: &Step, copies: &[CopyResult]) -> HashMap<String, Value> {
    step.outputs
        .iter()
        .filter_map(|output| {
            let OutputSource::Response(crate::experiment::selectors::ObservationSelector::Copies(inner)) = &output.from else {
                return None;
            };
            let values = copies
                .iter()
                .filter_map(|copy| copy.observation.as_ref())
                .filter(|observation| {
                    output.when_status.as_ref().is_none_or(|statuses| observation.http_status().is_some_and(|status| statuses.contains(&status)))
                })
                .map(|observation| match observation.select(inner) {
                    crate::observation::SelectedValue::Present(value) => value,
                    _ => Value::Null,
                })
                .collect();
            Some((output.name.clone(), Value::Array(values)))
        })
        .collect()
}

fn execute_step(
    step: &Step,
    adapter: &mut dyn StepProtocol,
    ctx: &CaseContext<'_>,
    changes: &CaseChanges<'_>,
    step_outputs: &StepOutputs,
    inspection: Option<Inspection<'_>>,
    deadline: super::deadline::Deadline,
) -> Result<(AdapterExecution, bool), RunError> {
    let inputs = match resolve_inputs(step, &[], ctx, step_outputs) {
        Ok(inputs) => inputs,
        Err(error) => return Ok((AdapterExecution::input_error(error), false)),
    };
    let changes = changes.for_step(step);
    let execution = adapter.execute(step, StepInput {
        deadline,
        bindings: &inputs.bindings,
        authorization: inputs.authorization,
        replacements: changes.replacements,
        json_example: changes.json_example,
        inspection,
        breakage: changes.breakage,
    })?;
    Ok((execution, inputs.sensitive_response))
}

fn resolve_inputs(
    step: &Step,
    overrides: &[Binding],
    ctx: &CaseContext<'_>,
    step_outputs: &StepOutputs,
) -> Result<ResolvedInputs, String> {
    let bindings = resolve_runtime_bindings(step.effective_bindings(overrides), ctx, step_outputs)?;
    let authorization = step.auth.as_ref().map(|auth| resolve_reference(&auth.bearer, ctx, step_outputs)).transpose()?;
    let sensitive_response = uses_sensitive_binding(step, overrides, step_outputs);
    Ok(ResolvedInputs { bindings, authorization, sensitive_response })
}

fn skipped_result(experiment: &Experiment, step_results: &[StepResult], step: &Step, missing: &MissingOutput<'_>) -> StepResult {
    let outcome = match refusal_reason(experiment, step_results, missing) {
        Some((producer_id, reason)) => StepOutcome::SkippedPendingRefusal { reason, producer_id },
        None => StepOutcome::Skipped { reason: missing.to_string() },
    };
    StepResult::without_response(step, outcome)
}

fn published_outputs(step: &Step, outputs: &HashMap<String, Value>, sensitive_response: bool) -> HashMap<String, PublishedOutput> {
    step.outputs
        .iter()
        .filter_map(|declaration| {
            let value = outputs.get(&declaration.name)?.clone();
            Some((declaration.name.clone(), PublishedOutput { value, sensitive: declaration.secret || sensitive_response }))
        })
        .collect()
}

fn resolve_runtime_bindings<'a>(
    bindings: impl Iterator<Item = &'a Binding>,
    ctx: &CaseContext<'_>,
    step_outputs: &StepOutputs,
) -> Result<Vec<Binding>, String> {
    bindings
        .map(|binding| {
            let value = match &binding.value {
                BindingValue::Literal(value) => value.clone(),
                BindingValue::Reference(reference) => {
                    resolve_reference(reference, ctx, step_outputs)?
                }
                BindingValue::Composite(parts) => {
                    let mut value = String::new();
                    for part in parts {
                        match part {
                            CompositePart::Literal(text) => value.push_str(text),
                            CompositePart::Reference(reference) => {
                                let resolved = resolve_reference(reference, ctx, step_outputs)?;
                                match resolved {
                                    Value::String(text) => value.push_str(&text),
                                    value_part => value.push_str(&value_part.to_string()),
                                }
                            }
                        }
                    }
                    Value::String(value)
                }
            };
            Ok(Binding {
                selector: binding.selector.clone(),
                value: BindingValue::Literal(value),
            })
        })
        .collect()
}

fn resolve_reference(
    reference: &Reference,
    ctx: &CaseContext<'_>,
    step_outputs: &StepOutputs,
) -> Result<Value, String> {
    let resolved = match reference {
        Reference::Env { name, default } => ctx
            .runtime
            .env_value(name, default.as_deref())
            .map(|value| Value::String(value.to_owned())),
        Reference::CaseId => Some(Value::String(ctx.case_id.clone())),
        Reference::StepOutput {
            step_id,
            output_name,
        } => step_outputs
            .get(step_id)
            .and_then(|outputs| outputs.get(output_name))
            .map(|output| output.value.clone()),
        Reference::TargetPort => ctx
            .runtime
            .target_port
            .map(|port| Value::String(port.to_string())),
    };
    resolved.ok_or_else(|| format!("required field '{reference}' has no example, default, or binding"))
}

#[derive(PartialEq, Eq)]
struct MissingOutput<'a> {
    step_id: &'a str,
    output_name: &'a str,
    for_auth: bool,
}

impl std::fmt::Display for MissingOutput<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "required output '{}.{}' not available", self.step_id, self.output_name)?;
        if self.for_auth {
            write!(f, " for auth")?;
        }
        Ok(())
    }
}

fn check_dependencies<'a>(
    step: &'a Step,
    overrides: &'a [Binding],
    step_outputs: &StepOutputs,
) -> Option<MissingOutput<'a>> {
    let available = |step_id: &str, output_name: &str| step_outputs.get(step_id).and_then(|o| o.get(output_name)).is_some();
    if let Some(auth) = &step.auth {
        if let crate::experiment::selectors::Reference::StepOutput { step_id, output_name } = &auth.bearer {
            if !available(step_id, output_name) {
                return Some(MissingOutput { step_id, output_name, for_auth: true });
            }
        }
    }
    step.effective_bindings(overrides).find_map(|binding| {
        binding.value.references().find_map(|reference| match reference {
            crate::experiment::selectors::Reference::StepOutput { step_id, output_name }
                if !available(step_id, output_name) =>
            {
                Some(MissingOutput { step_id, output_name, for_auth: false })
            }
            _ => None,
        })
    })
}

fn refusal_reason(experiment: &Experiment, step_results: &[StepResult], missing: &MissingOutput<'_>) -> Option<(String, String)> {
    let producer = step_results.iter().find(|result| result.step_id == missing.step_id)?;
    if let StepOutcome::SkippedPendingRefusal { reason, producer_id } = &producer.outcome {
        return Some((producer_id.clone(), reason.clone()));
    }
    let statuses = experiment
        .steps
        .iter()
        .find(|step| step.id == missing.step_id)?
        .outputs
        .iter()
        .find(|output| output.name == missing.output_name)?
        .when_status
        .as_ref()?;
    let status = producer.observation.as_ref().and_then(StepObservation::http_status)?;
    (producer.outcome == StepOutcome::Completed && producer.copies.is_empty()
        && (400..500).contains(&status) && !statuses.contains(&status)).then(|| {
        (producer.step_id.clone(), format!(
            "step '{}' answered {status}, outside the when_status of output '{}'",
            missing.step_id, missing.output_name,
        ))
    })
}

impl RuntimeInputs {
    fn prepare(
        experiment: &Experiment,
        target_port: Option<u16>,
        read_env: impl Fn(&str) -> Result<String, std::env::VarError>,
    ) -> Result<Self, PrepareError> {
        let mut environment = HashMap::new();
        for step in &experiment.steps {
            for (index, overrides) in step.copy_overrides().enumerate() {
                for reference in step.input_references(overrides) {
                    let error = match reference {
                        Reference::Env { name, default } => {
                            let raw = environment.entry(name.clone()).or_insert_with(|| read_env(name));
                            if environment_value(raw.as_deref(), default.as_deref()).is_some() {
                                continue;
                            }
                            PrepareError::Environment { step_id: step.id.clone(), name: name.clone() }
                        }
                        Reference::TargetPort if target_port.is_none() => {
                            PrepareError::TargetPort { step_id: step.id.clone() }
                        }
                        _ => continue,
                    };
                    if step.concurrency.is_some() {
                        return Err(PrepareError::ConcurrentCopy {
                            copy: index + 1,
                            source: Box::new(error),
                        });
                    }
                    return Err(error);
                }
            }
        }
        Ok(Self {
            environment,
            target_port,
        })
    }

    fn env_value<'a>(&'a self, name: &str, default: Option<&'a str>) -> Option<&'a str> {
        environment_value(self.environment.get(name)?.as_deref(), default)
    }
}

pub(crate) fn environment_value<'a>(
    value: Result<&'a str, &std::env::VarError>,
    default: Option<&'a str>,
) -> Option<&'a str> {
    match value {
        Ok("") if default.is_some() => default,
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => default,
        Err(std::env::VarError::NotUnicode(_)) => None,
    }
}

fn extract_step_outputs(
    step: &Step,
    observation: &StepObservation,
    sent: Option<&crate::observation::SentRequest>,
) -> HashMap<String, Value> {
    let mut outputs = HashMap::new();
    if step.protocol == ProtocolKind::HttpRaw && observation.is_truncated() {
        return outputs;
    }

    for output_decl in &step.outputs {
        if let Some(ref statuses) = output_decl.when_status {
            if !observation.http_status().is_some_and(|status| statuses.contains(&status)) {
                continue;
            }
        }

        let selected = match &output_decl.from {
            OutputSource::Response(selector) => observation.select(selector),
            OutputSource::Request(selector) => sent.map_or(crate::observation::SelectedValue::Missing, |sent| sent.select(selector)),
        };
        if let crate::observation::SelectedValue::Present(value) = selected {
            outputs.insert(output_decl.name.clone(), value);
        }
    }
    outputs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::http::transport::HttpObservation;
    use crate::experiment::selectors::ObservationSelector;
    use crate::observation::{select_response, ObservationError, SelectedValue};

    #[test]
    fn runs_a_workflow_with_a_non_http_adapter() {
        use crate::evaluation::Verdict;
        use crate::experiment::selectors::{InputSelector, JsonPathSegment};
        use crate::experiment::types::{
            ProtocolConfigs, ExpectCondition, ExplorationConfig, ExplorationStrategy, ValueMode,
            MaxCases, MutatorDecl, OracleDecl, OracleType, OutputDecl,
        };
        use crate::exploration::{run_enumeration, RunBudget};
        use serde_json::json;

        struct InMemory;

        impl StepProtocol for InMemory {
            fn execute(&mut self, step: &Step, input: StepInput<'_>) -> Result<AdapterExecution, RunError> {
                let result = if step.id == "source" {
                    assert!(input.replacements.is_empty());
                    json!({"value": "published"})
                } else {
                    let [binding] = input.bindings else {
                        panic!("expected one resolved binding");
                    };
                    let BindingValue::Literal(value) = &binding.value else {
                        panic!("expected a literal binding");
                    };
                    let variant = match input.replacements {
                        [] => "original",
                        [(selector, ReplacementValue::JsonString(value))] => {
                            assert_eq!(selector, "body.variant");
                            value
                        }
                        _ => panic!("expected one string replacement"),
                    };
                    json!({"value": value, "variant": variant})
                };
                Ok(AdapterExecution {
                    result: Ok(StepObservation::InMemory(result)),
                    requests_sent: 0,
                    request_diagnostic: None,
                    readiness_failure: None,
                    sent: None,
                })
            }

            fn accepts_authorization(&self, _: &str) -> bool { false }

            fn baseline_value(&self, _: &Step, selector: &str) -> Option<ReplacementValue> {
                assert_eq!(selector, "body.variant");
                Some(ReplacementValue::JsonString("original".into()))
            }

            fn accepts_variant(&self, _: &Step, _: &str, _: &ReplacementValue) -> bool { false }
            fn contract_fingerprint(&self) -> Option<[u8; 32]> { None }
        }

        let body_value = ObservationSelector::Body(vec![JsonPathSegment::Key("value".into())]);
        let body_variant = ObservationSelector::Body(vec![JsonPathSegment::Key("variant".into())]);
        let source = Step {
            id: "source".into(),
            protocol: ProtocolKind::InMemory,
            format: crate::formats::PayloadFormat::Json,
            operation_key: "publish".into(),
            body_example: None,
            bindings: Vec::new(),
            auth: None,
            outputs: vec![OutputDecl {
                name: "value".into(),
                from: OutputSource::Response(body_value.clone()),
                when_status: None,
                secret: true,
            }],
            mutators: Vec::new(),
            corpora: Vec::new(),
            key_mutators: Vec::new(),
            print: false,
            debug: None,
            oracles: Vec::new(),
            examples: Vec::new(),
            declared_statuses: Vec::new(),
            command: None,
            env_config: None,
            cli: None,
            concurrency: None,
        };
        let sink = Step {
            id: "sink".into(),
            operation_key: "consume".into(),
            bindings: vec![Binding {
                selector: InputSelector::BodyField(vec!["value".into()]),
                value: BindingValue::Reference(Reference::StepOutput {
                    step_id: "source".into(),
                    output_name: "value".into(),
                }),
            }],
            outputs: vec![OutputDecl {
                name: "variant".into(),
                from: OutputSource::Response(body_variant),
                when_status: None,
                secret: false,
            }],
            oracles: vec![OracleDecl {
                id: "received-published-value".into(),
                oracle_type: OracleType::Assert,
                kind: None,
                setup: true,
                select: Some(body_value),
                when_condition: None,
                expect: Some(ExpectCondition::Equals(crate::experiment::types::Expected::Literal(json!("published")))),
                record_reference: None,
            }],
            mutators: vec![MutatorDecl::Json {
                fields: Some(vec!["variant".into()]),
                mode: ValueMode::Text(crate::mutation::text::TextGenerator { alphabet: crate::mutation::text::Alphabet::Alphanum, length: crate::mutation::text::TextLength::NearBaseline }),
                values: vec![json!("original"), json!("changed")],
                field_schemas: HashMap::new(),
                lines: None,
                file: None,
                expect: None,
            }],
            ..source.clone()
        };
        let experiment = Arc::new(Experiment {
            name: "in-memory-workflow".into(),
            max_cases: MaxCases::new(2),
            exploration: ExplorationConfig { strategy: ExplorationStrategy::Enumerate },
            target: None,
            protocols: ProtocolConfigs { http: None, cli: None },
            steps: vec![source, sink],
            hidden: Vec::new(),
        });
        let protocols = HashMap::from([(ProtocolKind::InMemory, Box::new(InMemory) as Box<dyn StepProtocol>)]);
        let mut runner = WorkflowRunner::with_protocols(
            experiment.clone(), protocols, None, Arc::new(SchemaValidatorCache::new()),
        ).unwrap();
        let run = run_enumeration(&mut runner, &experiment, &mut RunBudget::new(2, None, None)).unwrap();
        assert_eq!(run.cases.len(), 1);
        for (result, variant) in [(&run.baseline_case, "original"), (&run.cases[0], "changed")] {
            assert_eq!(result.checks[1][0].evaluation.verdict, Verdict::Pass);
            let step = &result.execution.step_results[1];
            assert_eq!(step.extracted_outputs["variant"], json!(variant));
            assert!(step.sensitive_response);
        }
        assert!(run.findings.is_empty());
    }

    fn select_body(body: &[u8], path: &[&str]) -> SelectedValue {
        let response = HttpObservation {
            status: 200,
            headers: Vec::new(),
            body: body.to_vec(),
            truncated: false,
        };
        let selector = ObservationSelector::Body(path.iter().map(|part| (*part).into()).collect());
        select_response(&selector, &response)
    }

    #[test]
    fn extracts_scalar_and_nested_fields() {
        assert_eq!(
            select_body(br#"{"user":"test"}"#, &["user"]),
            SelectedValue::Present(Value::String("test".into()))
        );
        assert_eq!(
            select_body(
                br#"{"metadata":{"source":"nadir"}}"#,
                &["metadata", "source"]
            ),
            SelectedValue::Present(Value::String("nadir".into()))
        );
    }

    #[test]
    fn distinguishes_missing_null_and_invalid_json() {
        let body = br#"{"present":null}"#;
        assert_eq!(select_body(body, &["missing"]), SelectedValue::Missing);
        assert_eq!(
            select_body(body, &["present"]),
            SelectedValue::Present(Value::Null)
        );
        assert_eq!(
            select_body(b"not json", &["field"]),
            SelectedValue::Unavailable(ObservationError::InvalidJson)
        );
    }

    #[test]
    fn prepares_default_port_and_reads_each_named_variable_once() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/create-record/experiment.yaml");
        let configuration = crate::config::load_resolved(&path).unwrap();
        let mut experiment = configuration.experiment.as_ref().clone();
        let login = &mut experiment.steps[0];
        login.bindings.push(Binding {
            selector: crate::experiment::selectors::InputSelector::PathParam("port".into()),
            value: BindingValue::Reference(Reference::TargetPort),
        });
        login.bindings.push(Binding {
            selector: crate::experiment::selectors::InputSelector::BodyField(vec!["repeat".into()]),
            value: BindingValue::Reference(Reference::Env {
                name: "NADIR_FIXTURE_PASSWORD".into(),
                default: None,
            }),
        });
        let requests = std::cell::Cell::new(0);
        let port = url::Url::parse("http://127.0.0.1")
            .unwrap()
            .port_or_known_default();
        let runtime = RuntimeInputs::prepare(&experiment, port, |_| {
            requests.set(requests.get() + 1);
            Ok("captured-fixture-value".into())
        })
        .unwrap();
        let context = CaseContext {
            case_id: "test".into(),
            runtime: &runtime,
        };
        assert_eq!(requests.get(), 1);
        assert_eq!(
            resolve_reference(&Reference::TargetPort, &context, &HashMap::new()).unwrap(),
            "80"
        );

        let error = RuntimeInputs::prepare(&experiment, None, |_| Ok("fixture-value".into()));
        assert!(matches!(error, Err(PrepareError::TargetPort { step_id }) if step_id == "login"));
    }
}
