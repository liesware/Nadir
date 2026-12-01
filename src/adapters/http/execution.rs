use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use url::Url;

use super::contract::{build_baseline_input_with_example, ResolvedContract, ResolvedOperation};
use super::request;
use super::template;
use super::transport::HttpClient;
use crate::inspect::{Control, RequestTemplate, ResponseView};

const INSPECTED_BODY_BYTES: usize = 4096;
use crate::adapters::{AdapterExecution, StepProtocol, StepInput};
use crate::execution::runner::{PrepareError, RunError, StepOutcome};
use crate::experiment::selectors::{parse_input_selector, InputSelector};
use crate::experiment::types::{Binding, BindingValue, Concurrency, Experiment, ReplacementValue, Step};
use crate::observation::StepObservation;

pub(crate) struct HttpStepProtocol {
    client: HttpClient,
    contracts: Arc<HashMap<String, ResolvedContract>>,
    contract_path: String,
}

impl HttpStepProtocol {
    pub(crate) fn prepare(
        experiment: &Experiment,
        contracts: Arc<HashMap<String, ResolvedContract>>,
    ) -> Result<Self, PrepareError> {
        let config = experiment
            .protocols
            .http
            .as_ref()
            .ok_or(PrepareError::NoHttpProtocol)?;
        let base_url = Url::parse(&config.base_url).map_err(|_| PrepareError::InvalidBaseUrl)?;
        let client = HttpClient::new(base_url, Duration::from_millis(config.timeout_ms), config.remote, config.tls_skip_verify)
            .map_err(PrepareError::HttpClient)?;
        Ok(Self {
            client,
            contracts,
            contract_path: config.openapi_path.clone(),
        })
    }

    fn build_request(&self, step: &Step, input: &StepInput<'_>) -> Result<Prepared<'_>, RunError> {
        let operation = self
            .contract()
            .and_then(|contract| contract.operation(&step.operation_key))
            .ok_or(RunError::MissingContract)?;
        let bindings = match bindings_with_auth(input.bindings, input.authorization.as_ref()) {
            Ok(bindings) => bindings,
            Err(error) => return Ok(Prepared::Refused(AdapterExecution::input_error(error))),
        };
        Ok(match request::build_step_request_with_example(
            operation,
            &bindings,
            input.replacements,
            self.client.base_url(),
            step.body_example.as_ref(),
            step.format,
            input.json_example,
        ) {
            Ok(request) => Prepared::Ready(operation, request),
            Err(error) => Prepared::Refused(AdapterExecution::input_error(error.to_string())),
        })
    }

    fn outcome(
        response: Result<super::transport::HttpObservation, super::transport::TransportError>,
        run_limited: bool,
    ) -> Result<StepObservation, StepOutcome> {
        response.map(StepObservation::Http).map_err(|error| {
            if run_limited && matches!(error, super::transport::TransportError::Timeout(_)) {
                return StepOutcome::DeadlineExpired;
            }
            StepOutcome::TransportError {
                error: error.to_string(),
                transport_reason: Some(error.reason()),
                transport_phase: error.phase(),
            }
        })
    }

    fn finish(
        operation: &ResolvedOperation,
        request: request::ResolvedStepInput,
        result: Result<StepObservation, StepOutcome>,
        requests_sent: u32,
    ) -> AdapterExecution {
        AdapterExecution {
            request_diagnostic: result.is_err().then(|| request::request_diagnostic(operation, Some(&request))),
            readiness_failure: None,
            result,
            requests_sent,
            sent: Some(request.sent),
        }
    }

    pub(crate) fn target_port(&self) -> Option<u16> {
        self.client.base_url().port_or_known_default()
    }

    fn contract(&self) -> Option<&ResolvedContract> {
        self.contracts.get(&self.contract_path)
    }

    pub(crate) fn bearer_header(token: &str) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        let header = format!("Bearer {token}");
        http::HeaderValue::from_str(&header).ok()?;
        Some(header)
    }
}

pub(crate) fn bindings_with_auth<'a>(
    bindings: &'a [Binding],
    authorization: Option<&Value>,
) -> Result<Cow<'a, [Binding]>, String> {
    let mut bindings = Cow::Borrowed(bindings);
    if let Some(token) = authorization {
        let Some(token) = token.as_str().filter(|text| !text.is_empty()) else {
            return Err(request::InputBuildError::UnresolvedRequiredField {
                field: "bearer token".into(),
            }
            .to_string());
        };
        bindings.to_mut().push(Binding {
            selector: InputSelector::HeaderParam("Authorization".into()),
            value: BindingValue::Literal(Value::String(format!("Bearer {token}"))),
        });
    }
    Ok(bindings)
}

enum Prepared<'a> {
    Ready(&'a ResolvedOperation, request::ResolvedStepInput),
    Refused(AdapterExecution),
}

impl StepProtocol for HttpStepProtocol {
    fn execute(&mut self, step: &Step, input: StepInput<'_>) -> Result<AdapterExecution, RunError> {
        let (operation, request) = match self.build_request(step, &input)? {
            Prepared::Ready(operation, request) => (operation, request),
            Prepared::Refused(execution) => return Ok(execution),
        };
        let mut inspection = input.inspection;
        if let Some(inspection) = inspection.as_mut() {
            let view = template::request_view(&request);
            if inspection.inspector.before_send(step, &view, &inspection.secrets) == Control::Stop {
                return Err(RunError::StoppedByUser);
            }
        }
        let (at, run_limited) = input.deadline.limit(self.client.timeout());
        if input.deadline.expired() {
            return Ok(AdapterExecution::deadline_expired());
        }
        let before = self.client.requests_sent();
        let result = Self::outcome(self.client.execute_until(&request, at), run_limited);
        if let Some(inspection) = inspection.as_mut() {
            let response = match &result {
                Ok(StepObservation::Http(observation)) => ResponseView::Received {
                    status: observation.status,
                    body: observation.body[..observation.body.len().min(INSPECTED_BODY_BYTES)].to_vec(),
                },
                Err(StepOutcome::TransportError { error, .. }) => ResponseView::Failed { error: error.clone() },
                _ => ResponseView::Failed { error: "no response".into() },
            };
            inspection.inspector.after_send(step, &response, &inspection.secrets);
        }
        Ok(Self::finish(operation, request, result, self.client.requests_sent().wrapping_sub(before)))
    }

    fn execute_together(&mut self, items: Vec<(&Step, StepInput<'_>)>) -> Result<Vec<AdapterExecution>, RunError> {
        if items.len() > Concurrency::MAX_COPIES {
            return Err(RunError::Infrastructure(format!(
                "concurrent HTTP batch exceeds the {}-copy limit", Concurrency::MAX_COPIES,
            )));
        }
        let Some(deadline) = items.first().map(|(_, input)| input.deadline) else {
            return Ok(Vec::new());
        };
        let prepared = items
            .iter()
            .map(|(step, input)| self.build_request(step, input))
            .collect::<Result<Vec<_>, RunError>>()?;
        if deadline.expired() {
            return Ok(prepared.iter().map(|_| AdapterExecution::deadline_expired()).collect());
        }
        let (at, run_limited) = deadline.limit(self.client.timeout());
        let mut slots: Vec<Option<AdapterExecution>> = Vec::with_capacity(prepared.len());
        let mut ready = Vec::new();
        for (index, prepared) in prepared.into_iter().enumerate() {
            match prepared {
                Prepared::Ready(operation, request) => {
                    slots.push(None);
                    ready.push((index, operation, request));
                }
                Prepared::Refused(execution) => slots.push(Some(execution)),
            }
        }
        let client = &self.client;
        let before = client.requests_sent();
        let finished = run_request_workers(ready, |_| Ok(std::thread::Builder::new()), |(index, operation, request)| {
            let response = client.execute_until(&request, at);
            (index, Self::finish(operation, request, Self::outcome(response, run_limited), 0))
        })?;
        for (index, execution) in finished {
            slots[index] = Some(execution);
        }
        let mut executions: Vec<AdapterExecution> = slots.into_iter().flatten().collect();
        if let Some(first) = executions.first_mut() {
            first.requests_sent = client.requests_sent().wrapping_sub(before);
        }
        Ok(executions)
    }

    fn accepts_authorization(&self, value: &str) -> bool {
        Self::bearer_header(value).is_some()
    }

    fn baseline_value(&self, step: &Step, selector: &str) -> Option<ReplacementValue> {
        baseline_value(self.contract()?, step, selector)
    }

    fn accepts_variant(&self, step: &Step, selector: &str, value: &ReplacementValue) -> bool {
        let operation = self
            .contract()
            .and_then(|contract| contract.operation(&step.operation_key));
        let Some(operation) = operation else {
            return false;
        };
        if selector == crate::experiment::types::METHOD_SELECTOR {
            return matches!(value, ReplacementValue::JsonString(method) if crate::adapters::http::contract::HttpMethod::parse(method).is_some());
        }
        match (parse_input_selector(selector), value) {
            (Ok(InputSelector::HeaderParam(header)), ReplacementValue::HeaderAscii(_) | ReplacementValue::Absent) => {
                (header.eq_ignore_ascii_case("content-type") && operation.request_body.is_some())
                    || operation.header_params.iter().any(|param| param.name.eq_ignore_ascii_case(&header))
                    || step.bindings.iter().any(|binding| matches!(
                        &binding.selector,
                        InputSelector::HeaderParam(bound) if bound.eq_ignore_ascii_case(&header)
                    ))
            }
            (Ok(InputSelector::PathParam(name)), ReplacementValue::JsonString(_) | ReplacementValue::Absent) => {
                operation.path_params.iter().any(|param| param.name == name)
            }
            (Ok(InputSelector::BodyField(path)), ReplacementValue::JsonValue(_))
            | (Ok(InputSelector::BodyField(path)), ReplacementValue::Absent) => {
                operation.request_body.as_ref().is_some_and(|body| {
                    path.iter()
                        .try_fold(&body.schema.0, |schema, field| {
                            schema.get("properties")?.get(field)
                        })
                        .is_some()
                })
            }
            (Ok(InputSelector::BodyField(path)), ReplacementValue::JsonString(_)) => {
                operation.request_body.as_ref().is_some_and(|body| {
                    path.iter()
                        .try_fold(&body.schema.0, |schema, field| {
                            schema.get("properties")?.get(field)
                        })
                        .is_some_and(|schema| {
                            schema.get("type").is_none_or(|kind| {
                                kind.as_str() == Some("string")
                                    || kind.as_array().is_some_and(|types| {
                                        types.iter().any(|kind| kind.as_str() == Some("string"))
                                    })
                            })
                        })
                })
            }
            _ => false,
        }
    }

    fn contract_fingerprint(&self) -> Option<[u8; 32]> {
        self.contract().map(|contract| contract.fingerprint)
    }

    fn request_template(&self, step: &Step) -> Option<RequestTemplate> {
        let operation = self.contract()?.operation(&step.operation_key)?;
        template::request_template(operation, step, self.client.base_url())
    }
}

fn run_request_workers<T: Send, R: Send>(
    jobs: Vec<T>,
    worker_builder: impl Fn(usize) -> std::io::Result<std::thread::Builder>,
    run: impl Fn(T) -> R + Sync,
) -> Result<Vec<R>, RunError> {
    let start = std::sync::OnceLock::<bool>::new();
    let barrier = std::sync::Barrier::new(jobs.len());
    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(jobs.len());
        for (index, job) in jobs.into_iter().enumerate() {
            let (start, barrier, run) = (&start, &barrier, &run);
            let worker = worker_builder(index).and_then(|builder| {
                builder.spawn_scoped(scope, move || {
                    if !*start.wait() {
                        return None;
                    }
                    barrier.wait();
                    Some(run(job))
                })
            });
            match worker {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    start.set(false).expect("batch start state is set once");
                    return Err(RunError::Infrastructure(format!(
                        "could not start concurrent HTTP worker {}: {error}", index + 1,
                    )));
                }
            }
        }
        start.set(true).expect("batch start state is set once");
        Ok(workers.into_iter().filter_map(|worker| {
            worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }).collect())
    })
}



pub(crate) fn baseline_value(
    contract: &ResolvedContract,
    step: &Step,
    selector: &str,
) -> Option<ReplacementValue> {
    if selector == crate::experiment::types::METHOD_SELECTOR {
        let operation = contract.operation(&step.operation_key)?;
        return Some(ReplacementValue::JsonString(operation.method.as_str().into()));
    }
    if let Ok(target @ (InputSelector::HeaderParam(_) | InputSelector::PathParam(_))) =
        parse_input_selector(selector)
    {
        let literal = step.bindings.iter().find_map(|binding| {
            let same = match (&binding.selector, &target) {
                (InputSelector::HeaderParam(bound), InputSelector::HeaderParam(name)) => {
                    bound.eq_ignore_ascii_case(name)
                }
                (InputSelector::PathParam(bound), InputSelector::PathParam(name)) => bound == name,
                _ => false,
            };
            match (&binding.value, same) {
                (BindingValue::Literal(Value::String(text)), true) => Some(text.clone()),
                (BindingValue::Literal(other), true) => Some(other.to_string()),
                _ => None,
            }
        });
        let literal = match (literal, &target) {
            (Some(literal), _) => literal,
            (None, InputSelector::HeaderParam(name)) if name.eq_ignore_ascii_case("content-type") => {
                let operation = contract.operation(&step.operation_key)?;
                operation.request_body.as_ref()?;
                crate::formats::PayloadFormat::Json.media_type().to_owned()
            }
            (None, _) => return None,
        };
        return Some(match target {
            InputSelector::HeaderParam(_) => ReplacementValue::HeaderAscii(literal),
            _ => ReplacementValue::JsonString(literal),
        });
    }
    let path = selector.strip_prefix("body.")?;
    let operation = contract.operation(&step.operation_key)?;
    let body =
        build_baseline_input_with_example(operation, &step.bindings, step.body_example.as_ref())
            .ok()?;
    let value = crate::formats::json::get_path(&body, path)?;
    let text = value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned);
    Some(ReplacementValue::JsonString(text))
}

#[cfg(test)]
mod request_worker_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_failed_worker_start_cancels_the_whole_batch() {
        let started = AtomicUsize::new(0);
        let jobs = vec![(), (), ()];
        let result = run_request_workers(jobs, |index| {
            if index == 1 {
                return Err(std::io::Error::other("injected thread creation failure"));
            }
            Ok(std::thread::Builder::new())
        }, |()| {
            started.fetch_add(1, Ordering::Relaxed);
        });
        assert!(matches!(result, Err(RunError::Infrastructure(message))
            if message.contains("worker 2") && message.contains("injected thread creation failure")));
        assert_eq!(started.load(Ordering::Relaxed), 0);
    }
}
