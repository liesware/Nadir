use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

use crate::formats::PayloadFormat;
use crate::config::{
    validate_timeout, RawStep,
};
use crate::experiment::cli_command::CliCommand;
use crate::experiment::selectors::{
    self, Reference,
};
use crate::experiment::types::{
    EnvarVariable, EnvarVariableRule, ProtocolKind, Binding, BindingValue, FieldSchema, ValueMode, MutatorDecl, Step,
};

use crate::experiment::resolve::*;
use crate::experiment::types::{CliTarget, StepTarget};

pub(crate) fn resolve_step(raw_step: &RawStep, protocol_kind: ProtocolKind, context: &StepContext<'_>) -> Result<Step, ResolutionError> {
    let StepContext { references, position, experiment_dir, .. } = *context;
    let invalid = |detail| ResolutionError::UnsupportedConstruct {
        step_id: raw_step.id.clone(),
        detail,
    };

    CliCommand::parse(raw_step.command.as_deref()).map_err(|error| invalid(error.to_string()))?;
    let env_config = raw_step.env.clone();
    let mut bindings = Vec::new();
    let mut names: Vec<&String> = env_config.iter().flatten().map(|(name, _)| name).collect();
    names.sort();
    for name in names {
        let text = &env_config.as_ref().expect("names come from env")[name];
        let value = match selectors::parse_binding_value(&Value::String(text.clone())) {
            selectors::BindingParseResult::Error(error) => {
                return Err(invalid(format!("env.{name}: {error}")));
            }
            selectors::BindingParseResult::Reference(reference) => BindingValue::Reference(reference),
            selectors::BindingParseResult::Composite(parts) => BindingValue::Composite(parts),
            _ => continue,
        };
        if let Some(reference) = value.references()
            .find(|reference| matches!(reference, Reference::StepOutput { .. }))
        {
            return Err(invalid(format!(
                "env.{name}: {reference} is not available in a cli step; use ${{env.NAME}}, ${{case.id}} or ${{target.port}}"
            )));
        }
        bindings.push(Binding { selector: selectors::InputSelector::EnvVar(name.clone()), value });
    }

    let format = PayloadFormat::Json;

    let yaml_env = raw_step.env.clone().unwrap_or_default();
    let mut merged: HashMap<String, String> = HashMap::new();
    let mut from_env_file = Vec::new();
    if let Some(file) = &raw_step.env_file {
        for (name, value) in crate::adapters::cli::envfile::load(&experiment_dir.join(file)).map_err(&invalid)? {
            if !yaml_env.contains_key(&name) {
                from_env_file.push(name.clone());
            }
            merged.insert(name, value);
        }
    }
    merged.extend(yaml_env.clone());
    let workdir_copy = raw_step
        .workdir
        .as_ref()
        .map(|workdir| {
            resolve_workdir_copy(&workdir.copy, experiment_dir, &crate::adapters::cli::spec::RESERVED_FILES)
                .map_err(|detail| invalid(format!("workdir.copy: {detail}")))
        })
        .transpose()?;
    let service = match &raw_step.service {
        None => None,
        Some(service) => {
            let url = url::Url::parse(&service.ready.url)
                .map_err(|error| invalid(format!("service.ready.url: {error}")))?;
            crate::adapters::http::transport::check_destination(&url, false)
                .map_err(|error| invalid(format!("service.ready.url: {error}")))?;
            if service.ready.tls_skip_verify && url.scheme() != "https" {
                return Err(invalid("service.ready.tls_skip_verify only applies to an https url".into()));
            }
            validate_timeout("service.ready.timeout_ms", service.ready.timeout_ms).map_err(invalid)?;
            Some(crate::experiment::types::ServiceConfig {
                ready_url: url,
                ready_timeout: std::time::Duration::from_millis(service.ready.timeout_ms),
                tls_skip_verify: service.ready.tls_skip_verify,
            })
        }
    };

    let outputs = resolve_outputs(raw_step)?;
    let oracles = resolve_oracles(raw_step, references, position)?;

    let (mutators, corpora) = resolve_mutators_cli(raw_step, experiment_dir, &merged)?;

    Ok(Step {
        id: raw_step.id.clone(),
        protocol: protocol_kind,
        format,
        target: StepTarget::Cli(CliTarget {
            command: raw_step.command.clone(),
            env_config: if env_config.is_some() || raw_step.env_file.is_some() { Some(merged) } else { None },
            setup: crate::experiment::types::CliSetup {
                dir: experiment_dir.to_path_buf(),
                from_env_file,
                env_file: raw_step.env_file.clone(),
                workdir_copy,
                service,
            },
        }),
        bindings,
        auth: None,
        outputs,
        mutators,
        corpora,
        key_mutators: Vec::new(),
        oracles,
        examples: Vec::new(),
        print: raw_step.print.unwrap_or(false),
        debug: resolve_debug(raw_step)?,
        concurrency: None,
    })
}

pub(crate) fn resolve_mutators_cli(
    raw_step: &RawStep,
    experiment_dir: &Path,
    base_env: &HashMap<String, String>,
) -> Result<(Vec<MutatorDecl>, Vec<crate::mutation::text::Corpus>), ResolutionError> {
    let invalid = |detail| ResolutionError::UnsupportedConstruct {
        step_id: raw_step.id.clone(),
        detail,
    };
    let Some(cases) = &raw_step.cases else {
        return Ok((Vec::new(), Vec::new()));
    };
    let mut mutators: Vec<Option<MutatorDecl>> = Vec::new();
    let mut deferred = Vec::new();
    for raw in &cases.mutators {
        match raw.r#use.as_str() {
            "envar" if raw.mode.as_deref() == Some("spec") => {
                mutators.push(Some(resolve_envar_spec(raw, experiment_dir, base_env).map_err(&invalid)?));
            }
            "envfile" => {
                mutators.push(Some(resolve_envfile(raw_step, raw, experiment_dir).map_err(&invalid)?));
            }
            "json" => {
                mutators.push(Some(resolve_cli_json(raw_step, raw, experiment_dir).map_err(&invalid)?));
            }
            "body" => {
                mutators.push(Some(resolve_cli_body(raw_step, raw, experiment_dir).map_err(&invalid)?));
            }
            "envar" if matches!(
                raw.variables,
                Some(crate::config::EnvarVariables::All | crate::config::EnvarVariables::Spec)
            ) => {
                deferred.push((mutators.len(), raw));
                mutators.push(None);
            }
            "envar" => {
                let variables = raw.variables.as_ref().ok_or_else(|| {
                    invalid("'use: envar' requires 'variables'".into())
                })?;
                let resolved = resolve_envar_variables(variables, raw, experiment_dir, &[]).map_err(&invalid)?;
                if raw_step.env_file.is_some() {
                    if let Some(missing) = resolved.iter().find(|variable| !base_env.contains_key(&variable.name)) {
                        return Err(invalid(format!(
                            "envar variable '{}' is not in env_file or env",
                            missing.name
                        )));
                    }
                }
                mutators.push(Some(MutatorDecl::Envar { variables: resolved, skipped: Vec::new() }));
            }
            other => {
                return Err(invalid(format!("unknown mutator 'use: {other}' for protocol 'cli'")));
            }
        }
    }
    check_one_expect_per_field(mutators.iter().flatten()).map_err(&invalid)?;
    let mut claimed = HashSet::new();
    for mutator in mutators.iter().flatten() {
        if let MutatorDecl::Envar { variables, .. } = mutator {
            for variable in variables {
                if !claimed.insert(variable.name.clone()) {
                    return Err(invalid(format!(
                        "envar variable '{}' appears in more than one mutator of the step",
                        variable.name
                    )));
                }
            }
        }
    }
    for (index, raw) in deferred {
        let (candidates, skipped) = match raw.variables {
            Some(crate::config::EnvarVariables::Spec) => {
                let path = raw.spec.as_deref().ok_or_else(|| invalid("envar variables: spec requires 'spec'".into()))?;
                let spec = load_envar_spec(path, raw.only.as_deref(), experiment_dir).map_err(&invalid)?;
                let (used, skipped) = crate::adapters::cli::spec::applicable(&spec, base_env);
                (used.into_iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(), skipped)
            }
            _ => {
                let mut names: Vec<String> = base_env.keys().cloned().collect();
                names.sort();
                (names, Vec::new())
            }
        };
        let names: Vec<String> = candidates.into_iter().filter(|name| !claimed.contains(name)).collect();
        if names.is_empty() {
            return Err(invalid("envar variables: all/spec leaves no variable (the other mutators vary them all)".into()));
        }
        claimed.extend(names.iter().cloned());
        let variables = raw.variables.as_ref().expect("deferred mutators have variables");
        let resolved = resolve_envar_variables(variables, raw, experiment_dir, &names).map_err(&invalid)?;
        mutators[index] = Some(MutatorDecl::Envar { variables: resolved, skipped });
    }
    for mutator in mutators.iter().flatten() {
        let MutatorDecl::Envar { variables, .. } = mutator else { continue };
        for variable in variables {
            let EnvarVariableRule::Text(generator) = &variable.rule else { continue };
            if generator.flips().is_some() && !base_env.get(&variable.name).is_some_and(|value| !value.contains("${")) {
                return Err(invalid(format!(
                    "flips needs the literal value of '{}' in env or env_file to change (a ${{...}} reference has none)",
                    variable.name
                )));
            }
        }
    }
    Ok((mutators.into_iter().flatten().collect(), Vec::new()))
}

pub(crate) fn workdir_source(raw_step: &RawStep, mutator: &str, file: &str) -> Result<String, String> {
    raw_step
        .workdir
        .iter()
        .flat_map(|workdir| &workdir.copy)
        .find_map(|entry| match entry {
            crate::config::RawCopy::Same(path) if path == file => Some(path.clone()),
            crate::config::RawCopy::Renamed { from, to } if to == file => Some(from.clone()),
            _ => None,
        })
        .ok_or_else(|| format!("{mutator} '{file}' must be a destination of workdir.copy"))
}

pub(crate) fn resolve_cli_json(raw_step: &RawStep, raw: &crate::config::RawMutator, experiment_dir: &Path) -> Result<MutatorDecl, String> {
    use sha2::Digest;
    let file = raw.file.clone().ok_or("use: json in a cli step requires 'file'")?;
    let source = workdir_source(raw_step, "json file", &file)?;
    let bytes = std::fs::read(experiment_dir.join(&source)).map_err(|error| format!("json file source '{source}': {error}"))?;
    let base: Value = serde_json::from_slice(&bytes).map_err(|error| format!("json file source '{source}' is not JSON: {error}"))?;
    let fields = raw.fields.clone().unwrap_or_default();
    if let Some(missing) = fields.iter().find(|field| crate::formats::json::get_path(&base, field).is_none()) {
        return Err(format!("field '{missing}' is not in {source} (fields use dotted paths; numbers index arrays)"));
    }
    if raw.path.is_some() && (raw.mode.is_some() || raw.length.is_some()) {
        return Err("path takes no mode or length: each line of the file is a value".into());
    }
    let lines = match raw.path.as_deref() {
        None => None,
        Some("") => return Err("path must not be empty".into()),
        Some(path) => {
            let (lines, sha256) = crate::mutation::text::load_value_lines(&experiment_dir.join(path), true)
                .map_err(|error| format!("path '{path}': {error}"))?;
            Some(crate::experiment::types::ValueLines { path: path.to_owned(), sha256, lines })
        }
    };
    if raw.length.is_some() && !raw.mode.as_deref().is_some_and(crate::config::modes::is_generator) {
        return Err(format!("length requires mode: {}", crate::config::modes::generator_list()));
    }
    let default = if lines.is_some() { "file" } else { "edge_cases" };
    let mode = value_mode(raw, ModeSite::File, default)?;
    if let Some(field) = raw.flips.and_then(|_| fields.iter().find(|field| !crate::formats::json::get_path(&base, field).is_some_and(Value::is_string))) {
        return Err(format!("flips changes characters of a text value; field '{field}' of {source} is not a string"));
    }
    let field_schemas = fields
        .iter()
        .filter_map(|field| {
            let kind = match crate::formats::json::get_path(&base, field)? {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(number) if number.is_f64() => "number",
                Value::Number(_) => "integer",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            Some((field.clone(), FieldSchema { schema: serde_json::json!({ "type": kind }), required: true }))
        })
        .collect();
    Ok(MutatorDecl::Json {
        fields: Some(fields),
        mode,
        values: raw.values.clone().unwrap_or_default(),
        field_schemas,
        lines,
        file: Some(crate::experiment::types::JsonFile {
            file,
            base,
            sha256: format!("{:x}", sha2::Sha256::digest(&bytes)),
        }),
        expect: resolve_mutator_expect(raw_step, raw)?,
    })
}

pub(crate) fn resolve_cli_body(raw_step: &RawStep, raw: &crate::config::RawMutator, experiment_dir: &Path) -> Result<MutatorDecl, String> {
    let file = raw.file.clone().ok_or("use: body in a cli step requires 'file'")?;
    let source = workdir_source(raw_step, "body file", &file)?;
    let bytes = std::fs::read(experiment_dir.join(&source)).map_err(|error| format!("body file source '{source}': {error}"))?;
    let base = String::from_utf8(bytes).map_err(|_| format!("body file source '{source}' is not UTF-8 text"))?;
    let alphabet = body_alphabet(raw)?;
    Ok(MutatorDecl::Body {
        alphabet,
        plan: body_plan(raw),
        byte_sizes: byte_sizes(raw),
        file: Some(crate::experiment::types::BodyFile { file, base }),
        expect: resolve_mutator_expect(raw_step, raw)?,
    })
}

pub(crate) fn resolve_envfile(raw_step: &RawStep, raw: &crate::config::RawMutator, experiment_dir: &Path) -> Result<MutatorDecl, String> {
    use crate::adapters::cli::envbreak;
    use sha2::{Digest, Sha256};
    let file = raw.file.clone().ok_or("use: envfile requires 'file'")?;
    let source = workdir_source(raw_step, "envfile", &file)?;
    let base = std::fs::read(experiment_dir.join(&source)).map_err(|error| format!("envfile source '{source}': {error}"))?;
    if !envbreak::has_assignment(&base) {
        return Err(format!("envfile source '{source}' has no NAME=value line to break"));
    }
    let limits = raw.limits.unwrap_or_default();
    let mut cases = envbreak::catalog(
        envbreak::Limits { file_bytes: limits.file_bytes, value_bytes: limits.value_bytes, name_bytes: limits.name_bytes },
        raw.prohibited.as_deref().unwrap_or_default(),
    );
    if let Some(only) = &raw.only {
        let known = envbreak::known_names(&cases).join(", ");
        if let Some(unknown) = only.iter().find(|name| !cases.iter().any(|case| &case.name == *name)) {
            return Err(format!("envfile only: unknown case '{unknown}' (cases: {known})"));
        }
        cases.retain(|case| only.contains(&case.name));
    }
    let base_sha256 = format!("{:x}", Sha256::digest(&base));
    Ok(MutatorDecl::EnvFile { file, base, base_sha256, cases })
}

pub(crate) fn load_envar_spec(
    path: &str,
    only: Option<&[String]>,
    experiment_dir: &Path,
) -> Result<Vec<(String, crate::adapters::cli::spec::SpecRule)>, String> {
    let mut spec = crate::adapters::cli::spec::load(&experiment_dir.join(path))?;
    if let Some(only) = only {
        for name in only {
            if !spec.iter().any(|(known, _)| known == name) {
                return Err(format!("only: '{name}' is not in {path}"));
            }
        }
        spec.retain(|(name, _)| only.contains(name));
    }
    Ok(spec)
}

pub(crate) fn resolve_envar_spec(
    raw: &crate::config::RawMutator,
    experiment_dir: &Path,
    base_env: &HashMap<String, String>,
) -> Result<MutatorDecl, String> {
    let path = raw.spec.as_deref().ok_or("envar mode: spec requires 'spec'")?;
    if raw.variables.is_some() {
        return Err("envar mode: spec takes 'only', not 'variables'".into());
    }
    let spec = load_envar_spec(path, raw.only.as_deref(), experiment_dir)?;
    let (used, skipped) = crate::adapters::cli::spec::applicable(&spec, base_env);
    let variables = used
        .into_iter()
        .map(|(name, rule)| EnvarVariable { name: name.clone(), rule: EnvarVariableRule::Spec(rule.clone()) })
        .collect();
    Ok(MutatorDecl::Envar { variables, skipped })
}

pub(crate) fn resolve_envar_variables(
    variables: &crate::config::EnvarVariables,
    raw: &crate::config::RawMutator,
    experiment_dir: &Path,
    expanded: &[String],
) -> Result<Vec<EnvarVariable>, String> {
    let file = |path: &str| -> Result<EnvarVariableRule, String> {
        let (lines, sha256) = crate::mutation::text::load_value_lines(&experiment_dir.join(path), false)
            .map_err(|error| format!("envar path '{path}': {error}"))?;
        Ok(EnvarVariableRule::File { path: path.to_owned(), sha256, lines })
    };
    match variables {
        crate::config::EnvarVariables::List(_)
        | crate::config::EnvarVariables::All
        | crate::config::EnvarVariables::Spec => {
            let names = match variables {
                crate::config::EnvarVariables::List(names) => names.as_slice(),
                _ => expanded,
            };
            let rule = match (raw.mode.as_deref(), raw.path.as_deref(), &raw.values) {
                (None, Some(path), None) => file(path)?,
                (Some(_), None, None) => envar_rule(raw)?,
                (None, None, Some(values)) => EnvarVariableRule::Values(values.iter().map(envar_value_to_string).collect()),
                _ => return Err("list-form envar variables require exactly one of 'mode', 'path' or 'values'".into()),
            };
            Ok(names.iter().map(|name| EnvarVariable { name: name.clone(), rule: rule.clone() }).collect())
        }
        crate::config::EnvarVariables::Map(rules) => {
            let mut resolved = Vec::new();
            for (name, rule) in rules {
                let rule = match (&rule.value, &rule.values, &rule.path) {
                    (Some(value), None, None) => EnvarVariableRule::Fixed(envar_value_to_string(value)),
                    (None, Some(values), None) => {
                        EnvarVariableRule::Values(values.iter().map(envar_value_to_string).collect())
                    }
                    (None, None, Some(path)) => file(path)?,
                    _ => return Err(format!("envar variable '{name}' needs exactly one of 'value', 'values' or 'path'")),
                };
                resolved.push(EnvarVariable { name: name.clone(), rule });
            }
            resolved.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(resolved)
        }
    }
}

pub(crate) fn envar_rule(raw: &crate::config::RawMutator) -> Result<EnvarVariableRule, String> {
    let mode = raw.mode.as_deref().unwrap_or_default();
    let resolved = value_mode(raw, ModeSite::Envar, mode)?;
    if raw.length.is_some() && !matches!(resolved, ValueMode::Text(_)) {
        return Err(format!("envar mode: {mode} takes no 'length'"));
    }
    match resolved {
        ValueMode::Absent => Ok(EnvarVariableRule::Absent),
        ValueMode::EdgeCases => Ok(EnvarVariableRule::Catalog { unconstrained: false }),
        ValueMode::Unconstrained => Ok(EnvarVariableRule::Catalog { unconstrained: true }),
        ValueMode::Text(generator) => Ok(EnvarVariableRule::Text(generator)),
        _ => Err(format!("unknown envar mode '{mode}'")),
    }
}

pub(crate) fn envar_value_to_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}
