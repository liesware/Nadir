use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

use crate::adapters::registry::{definition_named, names_where, Observes};
use crate::adapters::http::contract::{self, ResolvedContract, ResolvedOperation};
use crate::config::modes::ModeOwner;
use crate::config::{
    output_status_filter, validate_single_body, RawExpectBlock, RawExperiment,
    RawExperimentBlock, RawStep,
};
use crate::experiment::selectors::{
    self, ObservationSelector, OutputSource, Reference,
};
use crate::experiment::step_references::{StepReferenceError, StepReferences};
use crate::experiment::types::{
    ProtocolConfigs, CliProtocolConfig, DebugMode,
    HttpField, MAX_DEBUG_AUTO_S, ProtocolKind, AuthConfig, Binding, CompositePart,
    CoverageConfig, CoverageTransport, ExpectCondition, Expected, ExplorationConfig, Pattern,
    ExplorationStrategy, Experiment, FieldSchema, HttpProtocolConfig, ValueMode,
    MaxCases, MutatorDecl, OracleDecl, OracleKind, OracleType, OutputDecl,
    Concurrency, CountComparison, ReadyConfig, Step, TargetConfig, TargetRestart, WhenCondition,
};

mod mutators;
mod oracles;
mod step;
mod target;

pub(crate) use mutators::*;
pub(crate) use oracles::*;
pub(crate) use step::*;
pub(crate) use target::*;

#[derive(Debug, thiserror::Error)]
pub enum ResolutionError {
    #[error("target requires protocols.http")]
    TargetWithoutHttp,
    #[error("target.{field}: {detail}")]
    InvalidTarget { field: String, detail: String },
    #[error("unknown protocol name: '{0}'")]
    UnknownProtocol(String),
    #[error("step '{step_id}': operation '{selector}' not found in contract for protocol '{protocol}'")]
    UnknownOperation {
        step_id: String,
        protocol: String,
        selector: String,
    },
    #[error("step '{step_id}': required path parameter '{parameter}' has no binding")]
    MissingPathBinding { step_id: String, parameter: String },
    #[error("step '{step_id}': unknown selector '{selector}'")]
    UnknownSelector { step_id: String, selector: String },
    #[error("step '{step_id}': forward reference to later step '{referenced_step}'")]
    ForwardReference {
        step_id: String,
        referenced_step: String,
    },
    #[error("step '{step_id}': outputs reference unknown step '{referenced_step}'")]
    UnknownStepReference {
        step_id: String,
        referenced_step: String,
    },
    #[error("step '{step_id}': referenced output '{output_name}' not declared on step '{ref_step}'")]
    MissingOutput {
        step_id: String,
        ref_step: String,
        output_name: String,
    },
    #[error("step '{step_id}': auth.bearer set but operation '{operation_id}' has no bearer security")]
    AuthOnUnsecuredOp {
        step_id: String,
        operation_id: String,
    },
    #[error("step '{step_id}': {detail}")]
    UnsupportedConstruct { step_id: String, detail: String },
    #[error("contract error: {0}")]
    Contract(#[from] contract::ContractError),
    #[error("step '{step_id}': unknown mutator mode '{mode}' (expected one of: {expected})")]
    InvalidMutatorMode { step_id: String, mode: String, expected: String },
    #[error("step '{step_id}': mutator type (use) missing")]
    MissingMutatorType { step_id: String },
    #[error("{0}")]
    InvalidHidden(String),
    #[error("protocols.http.base_url: {0}")]
    InvalidBaseUrl(String),
}

pub fn resolve_experiment(
    raw: RawExperiment,
    contracts: &HashMap<String, ResolvedContract>,
    experiment_dir: &Path,
) -> Result<Experiment, ResolutionError> {
    let block = raw.experiment;
    crate::config::validate_step_presence(&block.steps).map_err(|detail| {
        ResolutionError::UnsupportedConstruct { step_id: "(experiment)".into(), detail: detail.into() }
    })?;

    let exploration = resolve_exploration(&block)?;

    let protocols = resolve_protocols(&block, experiment_dir)?;
    let target = resolve_target(&block, experiment_dir)?;
    if target.is_some() && protocols.http.is_none() {
        return Err(ResolutionError::TargetWithoutHttp);
    }

    let steps = resolve_steps(&block.steps, &protocols, contracts, experiment_dir, target.as_ref())?;
    if matches!(exploration.strategy, ExplorationStrategy::Enumerate) {
        if let Some(step) = steps.iter().find(|step| !step.key_mutators.is_empty()) {
            return Err(ResolutionError::UnsupportedConstruct {
                step_id: step.id.clone(),
                detail: "generated key renames require strategy: fuzz".into(),
            });
        }
        let random_body = |mutator: &MutatorDecl| matches!(
            mutator,
            MutatorDecl::Body { plan: Some(plan), .. }
                if !matches!(plan, crate::mutation::body::EditPlan::Flips(flips) if flips.each.is_some())
        );
        if let Some(step) = steps.iter().find(|step| step.mutators.iter().any(random_body)) {
            return Err(ResolutionError::UnsupportedConstruct {
                step_id: step.id.clone(),
                detail: "use: body makes random cases and requires strategy: fuzz".into(),
            });
        }
    }

    let experiment = Experiment {
        name: block.name,
        max_cases: MaxCases::new(block.max_cases),
        exploration,
        target,
        protocols,
        steps,
        hidden: block.hidden.unwrap_or_default(),
    };
    resolve_hidden(&experiment)?;
    Ok(experiment)
}

fn resolve_hidden(experiment: &Experiment) -> Result<(), ResolutionError> {
    let mut used = experiment.env_references();
    for step in &experiment.steps {
        for name in step.env_config().into_iter().flat_map(|env| env.keys()) {
            used.push((name.clone(), None));
        }
    }
    let mut seen = HashSet::new();
    for name in &experiment.hidden {
        if !seen.insert(name.as_str()) {
            return Err(ResolutionError::InvalidHidden(format!("hidden variable '{name}' is listed twice")));
        }
        if !used.iter().any(|(known, _)| known == name) {
            return Err(ResolutionError::InvalidHidden(format!(
                "hidden variable '{name}' is not used in any ${{env.{name}}} reference"
            )));
        }
    }
    Ok(())
}

fn resolve_exploration(
    block: &RawExperimentBlock,
) -> Result<ExplorationConfig, ResolutionError> {
    let expl = match &block.exploration {
        Some(e) => e,
        None => {
            return Ok(ExplorationConfig {
                strategy: ExplorationStrategy::Enumerate,
            });
        }
    };

    let strategy = match expl.strategy.as_str() {
        "enumerate" => ExplorationStrategy::Enumerate,
        "fuzz" => ExplorationStrategy::Fuzz {
            max_execs: expl.max_execs.unwrap_or(10000),
            duration_s: expl.duration_s.unwrap_or(60),
            seed: expl.seed,
            max_fields: expl.max_fields,
        },
        other => {
            return Err(ResolutionError::UnsupportedConstruct {
                step_id: "(experiment)".into(),
                detail: format!("unknown strategy: '{}'", other),
            });
        }
    };

    Ok(ExplorationConfig { strategy })
}

fn resolve_protocols(
    block: &RawExperimentBlock,
    _experiment_dir: &Path,
) -> Result<ProtocolConfigs, ResolutionError> {
    let http = block.protocols.http.as_ref().map(|http_adapter| {
        HttpProtocolConfig {
            base_url: http_adapter.base_url.clone(),
            openapi_path: http_adapter.openapi.clone(),
            timeout_ms: http_adapter.timeout_ms,
            max_path_chars: http_adapter.max_path_chars.unwrap_or(crate::experiment::types::DEFAULT_MAX_PATH_CHARS),
            remote: http_adapter.remote,
            tls_skip_verify: http_adapter.tls_skip_verify,
        }
    });
    if let Some(http) = &http {
        use crate::adapters::http::transport::check_destination;
        let url = url::Url::parse(&http.base_url)
            .map_err(|error| ResolutionError::InvalidBaseUrl(format!("protocols.http.base_url: {error}")))?;
        check_destination(&url, http.remote)
            .map_err(|error| ResolutionError::InvalidBaseUrl(format!("protocols.http.base_url: {error}")))?;
        if let Some(target) = &block.target {
            if check_destination(&url, false).is_err() {
                return Err(ResolutionError::InvalidBaseUrl(
                    "target starts a local process; base_url must be a loopback address".into(),
                ));
            }
            crate::target::launch::ready_probe_url(&url, &target.ready.path)
                .map_err(|error| ResolutionError::InvalidBaseUrl(error.to_string()))?;
        }
        if http.tls_skip_verify && url.scheme() != "https" {
            return Err(ResolutionError::InvalidBaseUrl(
                "protocols.http.tls_skip_verify only applies to an https base_url".into(),
            ));
        }
    }
    if let Some(http) = &http {
        if !(1..=crate::experiment::types::MAX_PATH_CHARS_LIMIT).contains(&http.max_path_chars) {
            return Err(ResolutionError::UnsupportedConstruct {
                step_id: String::new(),
                detail: format!(
                    "protocols.http.max_path_chars must be between 1 and {}",
                    crate::experiment::types::MAX_PATH_CHARS_LIMIT
                ),
            });
        }
    }

    let cli = block.protocols.cli.as_ref().map(|cli_adapter| {
        CliProtocolConfig {
            timeout_ms: cli_adapter.timeout_ms,
        }
    });

    Ok(ProtocolConfigs { http, cli })
}

pub(crate) struct StepContext<'a> {
    pub(crate) protocols: &'a ProtocolConfigs,
    pub(crate) contracts: &'a HashMap<String, ResolvedContract>,
    pub(crate) references: &'a StepReferences<'a>,
    pub(crate) position: usize,
    pub(crate) experiment_dir: &'a Path,
    pub(crate) target: Option<&'a crate::experiment::types::TargetConfig>,
}

fn resolve_steps(
    raw_steps: &[RawStep],
    protocols: &ProtocolConfigs,
    contracts: &HashMap<String, ResolvedContract>,
    experiment_dir: &Path,
    target: Option<&crate::experiment::types::TargetConfig>,
) -> Result<Vec<Step>, ResolutionError> {
    let mut resolved_steps = Vec::new();
    let references = StepReferences::new(raw_steps);

    for (position, raw_step) in raw_steps.iter().enumerate() {
        let protocol_kind = ProtocolKind::parse(&raw_step.protocol)
            .ok_or_else(|| ResolutionError::UnknownProtocol(raw_step.protocol.clone()))?;

        let invalid = |detail| ResolutionError::UnsupportedConstruct {
            step_id: raw_step.id.clone(),
            detail,
        };
        if let Some(cases) = &raw_step.cases {
            validate_single_body(&cases.mutators).map_err(&invalid)?;
        }
        check_concurrent_protocol(raw_step).map_err(&invalid)?;

        let context = StepContext { protocols, contracts, references: &references, position, experiment_dir, target };
        resolved_steps.push(protocol_kind.resolve_step(raw_step, &context)?);
    }

    check_concurrent_groups(&resolved_steps)?;
    Ok(resolved_steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::http::resolve::{check_list_field, field_schema};
    use crate::config;
    use std::path::PathBuf;

    #[test]
    fn list_fields_follow_the_item_schema_and_need_elements_in_the_example() {
        let schema = serde_json::json!({"type": "object", "required": ["items"], "properties": {
            "profile": {"type": "string"},
            "items": {"type": "array", "items": {"type": "object", "required": ["plaintext"], "properties": {
                "plaintext": {"type": "string", "minLength": 1}, "ref": {"type": "string"}}}}}});
        let found = field_schema(&schema, "items.*.plaintext").unwrap();
        assert_eq!(found.schema["minLength"], 1);
        assert!(found.required);
        assert!(!field_schema(&schema, "items.0.ref").unwrap().required);
        assert!(field_schema(&schema, "profile.*").is_none());
        let example = serde_json::json!({"profile": "p", "items": [{"plaintext": "a"}, {"plaintext": "b"}]});
        assert!(check_list_field("items.*.plaintext", Some(&schema), Some(&example)).is_ok());
        assert!(check_list_field("items.1.plaintext", Some(&schema), Some(&example)).is_ok());
        assert!(check_list_field("items.*.plaintext", Some(&schema), None).is_ok());
        let rejected = [
            ("profile.*.x", serde_json::json!({}), "'profile' is not a list in the request schema"),
            ("items.2.plaintext", example.clone(), "has 2 elements in 'items'"),
            ("items.*.plaintext", serde_json::json!({"items": []}), "no elements in 'items'"),
            ("items.*.plaintext", serde_json::json!({"items": "x"}), "not a list in the body example"),
        ];
        for (field, example, fragment) in rejected {
            let error = check_list_field(field, Some(&schema), Some(&example)).unwrap_err();
            assert!(error.contains(fragment), "{field}: {error}");
        }
    }

    #[test]
    fn expect_takes_exactly_one_valid_condition() {
        let resolve = |raw: serde_json::Value| resolve_expect(&serde_json::from_value::<RawExpectBlock>(raw).unwrap());
        assert!(matches!(resolve(serde_json::json!({"matches": "^tok_[a-z]+$"})), Ok(ExpectCondition::Matches(_))));
        assert_eq!(resolve(serde_json::json!({"length_equals": 16})).unwrap(), ExpectCondition::LengthEquals(Expected::Literal(serde_json::json!(16))));
        assert_eq!(
            resolve(serde_json::json!({"length_equals": "${steps.encrypt.outputs.sent}"})).unwrap(),
            ExpectCondition::LengthEquals(Expected::Output { step_id: "encrypt".into(), output_name: "sent".into() })
        );
        assert_eq!(resolve(serde_json::json!({"contains": "tok_"})).unwrap(), ExpectCondition::Contains(Expected::Literal(serde_json::json!("tok_"))));
        assert_eq!(resolve(serde_json::json!({"not_contains": "4111"})).unwrap(), ExpectCondition::NotContains(Expected::Literal(serde_json::json!("4111"))));
        let rejected = [
            (serde_json::json!({"matches": "(unclosed"}), "invalid regex"),
            (serde_json::json!({"matches": "${steps.encrypt.outputs.sent}"}), "not a value from another step"),
            (serde_json::json!({"length_equals": -1}), "whole number"),
            (serde_json::json!({"length_equals": "16"}), "whole number"),
            (serde_json::json!({"length_equals": 1.5}), "whole number"),
            (serde_json::json!({"contains": "a", "matches": "a"}), "exactly one of"),
            (serde_json::json!({"one_of": []}), "exactly one of"),
            (serde_json::json!({"exists": false}), "exactly one of"),
            (serde_json::json!({}), "exactly one of"),
        ];
        for (raw, fragment) in rejected {
            let error = resolve(raw.clone()).unwrap_err();
            assert!(error.contains(fragment), "{raw}: {error}");
        }
    }

    #[test]
    fn expected_values_are_literals_the_case_id_or_one_whole_step_output() {
        let output = Expected::Output { step_id: "encrypt".into(), output_name: "sent".into() };
        assert_eq!(expected_value(&serde_json::json!("${steps.encrypt.outputs.sent}")).unwrap(), output);
        assert_eq!(output.to_string(), "${steps.encrypt.outputs.sent}");
        assert_eq!(expected_value(&serde_json::json!("${case.id}")).unwrap(), Expected::CaseId);
        for literal in [serde_json::json!(200), serde_json::json!(null), serde_json::json!("plain"), serde_json::json!("${7*7}"), serde_json::json!({"a": 1})] {
            assert_eq!(expected_value(&literal).unwrap(), Expected::Literal(literal));
        }
        assert!(expected_value(&serde_json::json!("${env.HOME}")).unwrap_err().contains("cannot be an expected value"));
        for partial in ["x-${steps.encrypt.outputs.sent}", "${steps.encrypt.output.sent}"] {
            assert!(expected_value(&serde_json::json!(partial)).unwrap_err().contains("not one whole"), "{partial}");
        }
    }

    fn examples_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples")
    }

    fn load_contracts() -> HashMap<String, ResolvedContract> {
        let mut contracts = HashMap::new();
        let openapi_path = examples_dir().join("create-record/openapi.yaml");
        let contract = contract::load_contract(&openapi_path).unwrap();
        contracts.insert("./openapi.yaml".into(), contract.clone());
        contracts.insert("../create-record/openapi.yaml".into(), contract);
        contracts
    }

    fn create_record_config() -> RawExperiment {
        serde_yaml::from_str(include_str!("../../../examples/create-record/experiment.yaml")).unwrap()
    }

    #[test]
    fn binding_references_validate_order_and_declared_outputs() {
        let contracts = load_contracts();
        for (value, raw_error, resolution_error) in [
            ("${steps.login.outputs.token}", None, None),
            ("prefix-${steps.login.outputs.token}-${case.id}", None, None),
            ("prefix-${steps.missing.outputs.token}", Some("unknown step"), Some("unknown step")),
            ("${steps.get_template.outputs.template_id}", Some("forward reference"), Some("forward reference")),
            ("${steps.post_record.outputs.reference}", Some("forward reference"), Some("forward reference")),
            ("${steps.login.outputs.missing}", None, Some("output 'missing' not declared")),
            ("${steps.login.output.token}", None, Some("invalid reference in binding 'header.Accept-Language'")),
        ] {
            let mut raw = create_record_config();
            raw.experiment.steps[1].bind.as_mut().unwrap()
                .insert("header.Accept-Language".into(), Value::String(value.into()));

            match raw_error {
                Some(expected) => {
                    let error = config::validate_raw_experiment(&raw).unwrap_err();
                    assert!(error.contains(expected), "{value}: {error}");
                }
                None => config::validate_raw_experiment(&raw).unwrap(),
            }
            let resolved = resolve_experiment(raw, &contracts, &examples_dir());
            match resolution_error {
                Some(expected) => {
                    let error = resolved.unwrap_err().to_string();
                    assert!(error.contains(expected), "{value}: {error}");
                }
                None => { resolved.unwrap(); }
            }
        }
    }

    #[test]
    fn bearer_cannot_reference_a_later_step() {
        let mut raw = create_record_config();
        raw.experiment.steps[1].auth.as_mut().unwrap().bearer =
            "${steps.post_record.outputs.reference}".into();
        assert!(config::validate_raw_experiment(&raw).unwrap_err().contains("forward reference"));
        assert!(matches!(
            resolve_experiment(raw, &load_contracts(), &examples_dir()),
            Err(ResolutionError::ForwardReference { step_id, referenced_step })
                if step_id == "get_template" && referenced_step == "post_record"
        ));
    }

    #[test]
    fn oracle_selectors_can_observe_the_current_or_an_earlier_step() {
        let mut raw = create_record_config();
        let oracle = &mut raw.experiment.steps[1].oracles[1];
        oracle.select = Some("steps.get_template.response.status".into());
        oracle.r#when = Some(config::RawWhenBlock {
            select: "steps.login.response.status".into(),
            equals: Value::from(200),
        });
        config::validate_raw_experiment(&raw).unwrap();
        let resolved = resolve_experiment(raw, &load_contracts(), &examples_dir()).unwrap();
        let oracle = &resolved.steps[1].oracles[1];
        assert!(matches!(oracle.select, Some(ObservationSelector::Status)));
        assert!(matches!(
            oracle.when_condition.as_ref().map(|when| &when.select),
            Some(ObservationSelector::Step { step_id, selector })
                if step_id == "login" && matches!(selector.as_ref(), ObservationSelector::Status)
        ));
    }

    #[test]
    fn oracle_selectors_reject_future_and_unknown_steps() {
        let contracts = load_contracts();
        for step in ["missing", "post_record"] {
            let mut raw = create_record_config();
            raw.experiment.steps[1].oracles[1].r#when = Some(config::RawWhenBlock {
                select: format!("steps.{step}.response.status"),
                equals: Value::from(200),
            });
            let validation = config::validate_raw_experiment(&raw);
            let error = resolve_experiment(raw, &contracts, &examples_dir()).unwrap_err();
            if step == "missing" {
                assert!(validation.unwrap_err().contains("references unknown step 'missing'"));
                assert!(matches!(
                    error,
                    ResolutionError::UnknownStepReference { referenced_step, .. }
                        if referenced_step == step
                ));
            } else {
                validation.unwrap();
                assert!(matches!(
                    error,
                    ResolutionError::ForwardReference { referenced_step, .. }
                        if referenced_step == step
                ));
            }
        }
    }

    #[test]
    fn test_resolves_create_record_experiment() {
        let path = examples_dir().join("create-record/experiment.yaml");
        let raw = config::load(&path).unwrap();
        let contracts = load_contracts();
        let exp = resolve_experiment(raw, &contracts, &examples_dir()).unwrap();

        assert_eq!(exp.name, "create-record");
        assert_eq!(exp.max_cases.get(), 12);
        assert_eq!(exp.steps.len(), 4);

        let login = &exp.steps[0];
        assert_eq!(login.id, "login");
        assert_eq!(login.http().unwrap().operation_key, "/login.POST");
        assert_eq!(login.bindings.len(), 2);
        assert_eq!(login.outputs.len(), 1);
        assert_eq!(login.outputs[0].name, "token");
        assert!(login.outputs[0].secret);
        assert_eq!(login.oracles.len(), 2);
        assert_eq!(login.oracles[0].oracle_type, OracleType::OpenApi);
        assert_eq!(login.oracles[1].id, "login-succeeds");
        assert!(login.oracles[1].setup);

        let get_tpl = &exp.steps[1];
        assert_eq!(get_tpl.id, "get_template");
        assert!(get_tpl.auth.is_some());
        assert_eq!(get_tpl.mutators.len(), 1);
        assert_eq!(get_tpl.outputs[0].name, "template_id");

        let post = &exp.steps[2];
        assert_eq!(post.id, "post_record");
        assert_eq!(post.bindings.len(), 3);

        let verify = &exp.steps[3];
        assert_eq!(verify.id, "verify_record");
        assert_eq!(verify.oracles.len(), 3);
        assert_eq!(verify.oracles[1].id, "accepted-create-persists");
        assert_eq!(verify.oracles[2].id, "rejected-create-does-not-persist");
    }

    #[test]
    fn test_resolves_fuzz_probe_experiment() {
        let path = examples_dir().join("fuzz-probe/experiment.yaml");
        let raw = config::load(&path).unwrap();
        let contracts = load_contracts();
        let exp = resolve_experiment(raw, &contracts, &examples_dir()).unwrap();

        assert_eq!(exp.name, "fuzz-probe");
        assert_eq!(exp.steps.len(), 2);
        assert!(matches!(
            exp.steps[1].mutators.as_slice(),
            [MutatorDecl::Json { mode: ValueMode::Schema, values, field_schemas, .. }]
                if values.len() == 3 && field_schemas["value"].required
        ));

        let probe = &exp.steps[0];
        assert_eq!(probe.http().unwrap().operation_key, "/probe.POST");
        assert!(matches!(
            exp.exploration.strategy,
            ExplorationStrategy::Fuzz { duration_s: 5, max_execs: 2000, seed: Some(1), max_fields: None }
        ));
        assert!(matches!(
            probe.mutators.as_slice(),
            [MutatorDecl::Json { mode: ValueMode::Unconstrained, .. }]
        ));
        assert!(exp.target.as_ref().is_some_and(|target| target.coverage.is_none()));
    }

    #[test]
    fn test_rejects_unknown_operation() {
        let mut block = RawExperimentBlock {
            name: "test".into(),
            max_cases: 4,
            exploration: None,
            target: None,
            protocols: config::RawProtocols { http: None, cli: None },
            steps: vec![],
            hidden: None,
        };

        block.steps.push(RawStep {
            id: "s1".into(),
            protocol: "http".into(),
            format: None,
            operation_id: Some("nonexistent".into()),
            operation_path: None,
            body_example: None,
            bind: None,
            auth: None,
            outputs: None,
            cases: None,
            oracles: vec![],
            print: None,
            debug: None,
            command: None,
            env: None,
            env_file: None,
            workdir: None,
            service: None,
            concurrent: None,
            write: None,
        });

        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };

        let contracts = load_contracts();
        let err = resolve_experiment(raw, &contracts, &examples_dir()).unwrap_err();
        assert!(
            matches!(err, ResolutionError::UnknownOperation { .. }),
            "expected UnknownOperation, got {:?}",
            err
        );
    }

    #[test]
    fn test_field_schema_follows_nested_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["metadata"],
            "properties": {
                "metadata": {
                    "type": "object",
                    "required": ["source"],
                    "properties": { "source": { "type": "string" }, "note": { "type": "string" } }
                }
            }
        });
        let source = field_schema(&schema, "metadata.source").unwrap();
        assert!(source.required);
        assert_eq!(source.schema["type"], "string");
        assert!(!field_schema(&schema, "metadata.note").unwrap().required);
        assert!(field_schema(&schema, "metadata").unwrap().required);
        assert!(field_schema(&schema, "metadata.missing").is_none());
    }

    #[test]
    fn test_schema_mode_needs_the_field_in_the_request_schema() {
        let path = examples_dir().join("fuzz-probe/experiment.yaml");
        let source = std::fs::read_to_string(&path).unwrap();
        let contracts = load_contracts();
        let resolve = |yaml: &str| {
            resolve_experiment(config::parse(yaml).unwrap(), &contracts, &examples_dir())
        };
        assert!(resolve(&source).is_ok());
        let error = resolve(&source.replace("fields: [value]\n            mode: schema", "fields: [nope]\n            mode: schema"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("needs field 'nope'"), "{error}");
    }

    #[test]
    fn test_rejects_auth_on_unsecured_op() {
        use crate::config::RawHttpProtocol;

        let mut block = RawExperimentBlock {
            name: "test".into(),
            max_cases: 4,
            exploration: None,
            target: None,
            protocols: config::RawProtocols {
                http: Some(RawHttpProtocol {
                    base_url: "http://127.0.0.1:8080".into(),
                    openapi: "./openapi.yaml".into(),
                    timeout_ms: 2000,
                    max_path_chars: None,
            remote: false,
            tls_skip_verify: false,
                }),
                cli: None,
            },
            steps: vec![],
            hidden: None,
        };

        block.steps.push(RawStep {
            id: "s1".into(),
            protocol: "http".into(),
            format: None,
            operation_id: Some("login".into()),
            operation_path: None,
            body_example: None,
            bind: None,
            auth: Some(config::RawAuth {
                bearer: "${env.TOKEN}".into(),
            }),
            outputs: None,
            cases: None,
            oracles: vec![],
            print: None,
            debug: None,
            command: None,
            env: None,
            env_file: None,
            workdir: None,
            service: None,
            concurrent: None,
            write: None,
        });

        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };

        let contracts = load_contracts();
        let err = resolve_experiment(raw, &contracts, &examples_dir()).unwrap_err();
        assert!(
            matches!(err, ResolutionError::AuthOnUnsecuredOp { .. }),
            "expected AuthOnUnsecuredOp, got {:?}",
            err
        );
    }
}
