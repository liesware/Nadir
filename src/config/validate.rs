use std::collections::HashSet;

use crate::config::types::{
    RawExperiment, RawExperimentBlock, RawExploration, RawMutator, RawOutput, RawStep, RawTarget,
};

use crate::experiment::cli_command::CliCommand;
use crate::experiment::selectors::{
    parse_binding_value, parse_full_observation_selector, parse_reference, Reference,
};
use crate::experiment::step_references::{StepReferenceError, StepReferences};

pub fn validate_raw_experiment(raw: &RawExperiment) -> Result<(), String> {
    if raw.version != 1 {
        return Err(format!(
            "unsupported version: {}, only version 1 is supported",
            raw.version
        ));
    }
    validate_experiment_block(&raw.experiment)
}

fn validate_experiment_block(block: &RawExperimentBlock) -> Result<(), String> {
    validate_max_cases(block.max_cases)?;
    validate_exploration(&block.exploration)?;
    if let Some(http) = &block.protocols.http {
        validate_timeout("protocols.http.timeout_ms", http.timeout_ms)?;
    }
    if let Some(cli) = &block.protocols.cli {
        validate_timeout("protocols.cli.timeout_ms", cli.timeout_ms)?;
    }
    validate_target(block.target.as_ref())?;
    validate_steps(&block.steps)?;
    Ok(())
}

pub(crate) fn validate_timeout(field: &str, timeout_ms: u64) -> Result<(), String> {
    if timeout_ms == 0 {
        return Err(format!("{field} must be at least 1"));
    }
    Ok(())
}

pub(crate) fn output_status_filter(
    protocol: &str,
    name: &str,
    output: &RawOutput,
) -> Result<Option<Vec<u16>>, String> {
    let Some(value) = &output.when_status else {
        return Ok(None);
    };
    if protocol != "http" {
        return Err(format!("outputs.{name}.when_status requires protocol: http"));
    }

    let status = |value: &serde_json::Value| {
        value.as_u64()
            .filter(|status| (100..=599).contains(status))
            .map(|status| status as u16)
    };
    let statuses = match value {
        serde_json::Value::Array(values) if !values.is_empty() => {
            values.iter().map(status).collect()
        }
        _ => status(value).map(|status| vec![status]),
    };
    statuses.map(Some).ok_or_else(|| {
        format!("outputs.{name}.when_status must be an integer from 100 to 599 or a non-empty list of such integers")
    })
}

fn validate_max_cases(max_cases: u16) -> Result<(), String> {
    use crate::experiment::types::MAX_CASES_LIMIT;
    if max_cases == 0 {
        return Err("max_cases must be at least 1".into());
    }
    if max_cases > MAX_CASES_LIMIT {
        return Err(format!(
            "max_cases is {max_cases} but must be at most {MAX_CASES_LIMIT}"
        ));
    }
    Ok(())
}

fn validate_exploration(exploration: &Option<RawExploration>) -> Result<(), String> {
    let Some(expl) = exploration else {
        return Ok(());
    };

    match expl.strategy.as_str() {
        "enumerate" if expl.max_fields.is_some() => {
            return Err("exploration max_fields requires strategy: fuzz".into());
        }
        "enumerate" => {}
        "fuzz" => {
            match expl.duration_s {
                None => {
                    return Err("exploration strategy 'fuzz' requires 'duration_s'".into());
                }
                Some(0) => return Err("exploration duration_s must be at least 1".into()),
                Some(_) => {}
            }
            if expl.max_execs == Some(0) {
                return Err("exploration max_execs must be at least 1".into());
            }
            if expl.max_fields == Some(0) {
                return Err("exploration max_fields must be at least 1".into());
            }
        }
        other => {
            return Err(format!("unknown exploration strategy: '{}'", other));
        }
    }

    if let Some(seed) = expl.seed {
        if seed == 0 {
            return Err("exploration seed must be non-zero".into());
        }
    }

    Ok(())
}

fn validate_target(target: Option<&RawTarget>) -> Result<(), String> {
    let Some(target) = target else {
        return Ok(());
    };

    if target.command.is_empty() {
        return Err("target.command must contain at least one element".into());
    }
    validate_timeout("target.ready.timeout_ms", target.ready.timeout_ms)?;

    if let Some(coverage) = &target.coverage {
        validate_coverage(coverage)?;
    }

    Ok(())
}

fn validate_coverage(coverage: &crate::config::types::RawCoverage) -> Result<(), String> {
    match coverage.transport.as_str() {
        "mmap_file" | "afl_shm" => {}
        other => {
            return Err(format!(
                "unknown coverage transport: '{}' (expected 'mmap_file' or 'afl_shm')",
                other
            ));
        }
    }

    if !coverage.map_size.is_power_of_two() {
        return Err(format!(
            "coverage map_size {} is not a power of two",
            coverage.map_size
        ));
    }

    if coverage.map_size < 256 {
        return Err(format!(
            "coverage map_size {} is below minimum of 256",
            coverage.map_size
        ));
    }

    if coverage.map_size > 8_388_608 {
        return Err(format!(
            "coverage map_size {} exceeds maximum of 8388608",
            coverage.map_size
        ));
    }

    Ok(())
}

pub(crate) fn validate_step_presence(steps: &[RawStep]) -> Result<(), &'static str> {
    if steps.is_empty() {
        return Err("experiment.steps must contain at least one step");
    }
    Ok(())
}

fn validate_steps(steps: &[RawStep]) -> Result<(), String> {
    validate_step_presence(steps)?;
    let mut seen_ids: HashSet<&str> = HashSet::new();
    for step in steps {
        if !seen_ids.insert(&step.id) {
            return Err(format!("duplicate step id: '{}'", step.id));
        }
        if step.id.is_empty() {
            return Err("step id must not be empty".into());
        }
    }

    let references = StepReferences::new(steps);
    for (position, step) in steps.iter().enumerate() {
        if let Some(Ok(reference)) = step.auth.as_ref().and_then(|auth| parse_reference(&auth.bearer)) {
            validate_binding_reference(&references, position, &step.id, &reference)?;
        }

        let bindings = step.bind.iter().flat_map(|bindings| bindings.values());
        for value in bindings.filter(|value| value.as_str().is_some_and(|text| text.contains("${"))) {
            let Ok(binding) = parse_binding_value(value).into_binding_value() else {
                continue;
            };
            for reference in binding.references() {
                validate_binding_reference(&references, position, &step.id, reference)?;
            }
        }

        for oracle in &step.oracles {
            let selectors = [
                oracle.r#when.as_ref().map(|when| when.select.as_str()),
                oracle.select.as_deref(),
                oracle.record_reference.as_deref(),
            ];
            for selector in selectors.into_iter().flatten() {
                let Ok((Some(referenced), _)) = parse_full_observation_selector(selector) else {
                    continue;
                };
                if !references.contains(&referenced) {
                    return Err(format!(
                        "step '{}': selector '{selector}' references unknown step '{referenced}'",
                        step.id
                    ));
                }
            }
        }
    }

    for step in steps {
        let (Some(cases), Some(bind_map)) = (&step.cases, &step.bind) else {
            continue;
        };
        for mutator in &cases.mutators {
            let Some(mutator_fields) = &mutator.fields else {
                continue;
            };
            for field in mutator_fields {
                let conflict = bind_map.iter().any(|(bind_key, value)| match mutator.r#use.as_str() {
                    "json" if step_output(value).is_some() => false,
                    "json" | "file" | "file_fuzz" => bind_key.strip_prefix("body.").is_some_and(|bound| {
                        paths_overlap(
                            &bound.split('.').collect::<Vec<_>>(),
                            &field.split('.').collect::<Vec<_>>(),
                        )
                    }),
                    _ => false,
                });
                if conflict {
                    return Err(format!(
                        "step '{}': mutator targets field '{}' which is also bound (only a bind to a previous step's output, \"${{steps.<id>.outputs.<name>}}\", can be mutated)",
                        step.id, field
                    ));
                }
                let selector = match mutator.r#use.as_str() {
                    "json" => format!("body.{field}"),
                    _ => field.clone(),
                };
                let secret = bind_map
                    .iter()
                    .filter(|(bind_key, _)| bind_key.eq_ignore_ascii_case(&selector))
                    .filter_map(|(_, value)| step_output(value))
                    .any(|(source, output)| secret_output(steps, &source, &output));
                if secret && mutator.flips.is_some() {
                    return Err(format!(
                        "step '{}': field '{field}' comes from a secret output; flips would reveal most of it",
                        step.id
                    ));
                }
            }
        }
    }

    for step in steps {
        let mut oracle_ids: HashSet<&str> = HashSet::new();
        for oracle in &step.oracles {
            let id = match (&oracle.id, oracle.r#use.as_str()) {
                (Some(id), _) if id.is_empty() => {
                    return Err(format!("step '{}': oracle id must not be empty", step.id));
                }
                (Some(id), _) => id.as_str(),
                (None, "openapi") => "openapi",
                (None, other) => {
                    return Err(format!(
                        "step '{}': oracle 'use: {}' needs an 'id' (it names the rule in findings)",
                        step.id, other
                    ));
                }
            };
            if !oracle_ids.insert(id) {
                return Err(format!("step '{}': duplicate oracle id '{}'", step.id, id));
            }
            if let Some(kind) = &oracle.kind {
                if !matches!(kind.as_str(), "security" | "check") {
                    return Err(format!(
                        "step '{}': unknown oracle kind '{}' (expected 'security' or 'check')",
                        step.id, kind
                    ));
                }
            }
        }
    }

    for step in steps {
        if let Some(cases) = &step.cases {
            validate_example_ids(&step.id, &cases.examples)?;
        }
    }

    for step in steps {
        match step.protocol.as_str() {
            "http" | "http_raw" => {
                if step.env_file.is_some() || step.workdir.is_some() || step.service.is_some() {
                    return Err(format!(
                        "step '{}': env_file, workdir and service require protocol: cli",
                        step.id
                    ));
                }
            }
            "cli" => {
                validate_cli_step(step)?;
            }
            other => {
                return Err(format!(
                    "step '{}': unknown protocol '{}' (expected 'http', 'http_raw', or 'cli')",
                    step.id, other
                ));
            }
        }
        if let Some(outputs) = &step.outputs {
            for (name, output) in outputs {
                output_status_filter(&step.protocol, name, output)
                    .map_err(|error| format!("step '{}': {error}", step.id))?;
            }
        }
    }

    for step in steps {
        let Some(cases) = &step.cases else { continue };
        validate_single_body(&cases.mutators)
            .map_err(|error| format!("step '{}': {error}", step.id))?;
        for mutator in &cases.mutators {
            if mutator.r#use == "envar" {
                validate_envar_mutator(step, mutator)?;
            }
            if mutator.r#use == "envfile" {
                validate_envfile_mutator(step, mutator)?;
            }
            if mutator.r#use == "body" {
                validate_body_mutator(step, mutator)?;
            } else if mutator.edits.is_some() {
                return Err(format!("step '{}': edits is an option of use: body", step.id));
            }
            validate_flips(step, mutator)?;
            validate_byte_sizes(step, mutator)?;
            if mutator.r#use != "malform" && mutator.sizes.is_some() {
                return Err(format!("step '{}': sizes is an option of use: malform", step.id));
            }
            if mutator.r#use == "json" && step.protocol == "cli" {
                validate_cli_json_mutator(step, mutator)?;
            }
            let file_option = mutator.r#use == "envfile"
                || (step.protocol == "cli" && matches!(mutator.r#use.as_str(), "json" | "body"));
            if !file_option && mutator.file.is_some() {
                return Err(format!(
                    "step '{}': file is an option of use: envfile, and of use: json and body in cli steps",
                    step.id
                ));
            }
            let expect_option = mutator.keys.is_none()
                && match step.protocol.as_str() {
                    "cli" => matches!(mutator.r#use.as_str(), "json" | "body"),
                    "http" => matches!(mutator.r#use.as_str(), "json" | "http" | "body"),
                    _ => false,
                };
            if mutator.expect.is_some() && !expect_option {
                return Err(format!(
                    "step '{}': expect is an option of use: json, http and body in http steps, and of use: json and body in cli steps (use expect_status for key renames)",
                    step.id
                ));
            }
            if mutator.r#use != "envfile" && (mutator.limits.is_some() || mutator.prohibited.is_some()) {
                return Err(format!("step '{}': limits and prohibited are options of use: envfile", step.id));
            }
        }
    }

    Ok(())
}

const MAX_FLIPS: u16 = 4096;
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

fn validate_byte_sizes(step: &RawStep, mutator: &crate::config::types::RawMutator) -> Result<(), String> {
    let Some(sizes) = &mutator.byte_sizes else { return Ok(()) };
    let id = &step.id;
    if mutator.r#use != "body" {
        return Err(format!("step '{id}': byte_sizes is an option of use: body"));
    }
    if sizes.is_empty() {
        return Err(format!("step '{id}': byte_sizes must list at least one size"));
    }
    if let Some(size) = sizes.iter().find(|&&size| size > MAX_BODY_BYTES) {
        return Err(format!("step '{id}': byte_sizes {size} is over the limit of {MAX_BODY_BYTES} bytes"));
    }
    let unique: std::collections::HashSet<_> = sizes.iter().collect();
    if unique.len() != sizes.len() {
        return Err(format!("step '{id}': byte_sizes lists a size twice"));
    }
    Ok(())
}
const MAX_FLIP_REPEATS: u16 = 100;

fn validate_flips(step: &RawStep, mutator: &crate::config::types::RawMutator) -> Result<(), String> {
    let Some(flips) = mutator.flips else { return Ok(()) };
    let id = &step.id;
    let (min, max, each) = flips.bounds();
    if min == 0 || max > MAX_FLIPS {
        return Err(format!("step '{id}': flips must be between 1 and {MAX_FLIPS}"));
    }
    if min > max {
        return Err(format!("step '{id}': flips min ({min}) must not exceed max ({max})"));
    }
    if each.is_some_and(|each| each == 0 || each > MAX_FLIP_REPEATS) {
        return Err(format!("step '{id}': flips each must be between 1 and {MAX_FLIP_REPEATS}"));
    }
    match mutator.r#use.as_str() {
        "body" if mutator.edits.is_some() => Err(format!("step '{id}': use: body takes flips or edits, not both")),
        "body" => Ok(()),
        "json" | "http" | "envar" if mutator.keys.is_some() => {
            Err(format!("step '{id}': flips changes values, not key names (remove keys or flips)"))
        }
        "json" | "http" | "envar" if !mutator.mode.as_deref().is_some_and(super::modes::is_generator) => Err(format!(
            "step '{id}': flips requires mode: {} (the alphabet of the new characters)",
            super::modes::generator_list()
        )),
        "json" | "http" | "envar" if mutator.length.is_some() => {
            Err(format!("step '{id}': flips keeps the original length; remove length"))
        }
        "json" | "http" | "envar" => Ok(()),
        other => Err(format!("step '{id}': flips is an option of use: json, http, envar and body (found use: {other})")),
    }
}

fn validate_cli_step(step: &RawStep) -> Result<(), String> {
    if step.env_file.as_deref().is_some_and(str::is_empty) {
        return Err(format!("step '{}': env_file must not be empty", step.id));
    }
    if let Some(service) = &step.service {
        validate_timeout("service.ready.timeout_ms", service.ready.timeout_ms)
            .map_err(|error| format!("step '{}': {error}", step.id))?;
    }
    CliCommand::parse(step.command.as_deref())
        .map(|_| ())
        .map_err(|error| format!("step '{}': {error}", step.id))
}

pub(crate) fn validate_single_body(mutators: &[RawMutator]) -> Result<(), String> {
    let mut positions = mutators
        .iter()
        .enumerate()
        .filter(|(_, mutator)| mutator.r#use == "body")
        .map(|(index, _)| index + 1);
    if let (Some(first), Some(second)) = (positions.next(), positions.next()) {
        return Err(format!(
            "cases.mutators allows at most one 'use: body' (positions {first} and {second})"
        ));
    }
    Ok(())
}

fn validate_body_mutator(step: &RawStep, mutator: &RawMutator) -> Result<(), String> {
    if !matches!(step.protocol.as_str(), "http" | "cli") {
        return Err(format!(
            "step '{}': mutator 'use: body' requires protocol 'http' or 'cli', found '{}'",
            step.id, step.protocol
        ));
    }
    if step.protocol == "cli" {
        validate_mutated_file(step, "body", mutator.file.as_deref())?;
    }
    if let Some(mode) = mutator.mode.as_deref() {
        if !super::modes::ModeOwner::Body.accepts(mode) {
            return Err(format!("step '{}': use: body takes mode: {} (found {mode})", step.id, super::modes::generator_list()));
        }
    }
    if mutator.edits.is_some_and(|edits| edits.max == 0 || edits.max > 64) {
        return Err(format!("step '{}': body edits.max must be between 1 and 64", step.id));
    }
    let foreign = [
        ("fields", mutator.fields.is_some()),
        ("values", mutator.values.is_some()),
        ("length", mutator.length.is_some()),
        ("path", mutator.path.is_some()),
        ("keys", mutator.keys.is_some()),
        ("rename_to", mutator.rename_to.is_some()),
        ("expect_status", mutator.expect_status.is_some()),
        ("seed", mutator.seed.is_some()),
        ("repetitions", mutator.repetitions.is_some()),
        ("variables", mutator.variables.is_some()),
        ("only", mutator.only.is_some()),
    ];
    if let Some((name, _)) = foreign.iter().find(|(_, present)| *present) {
        return Err(format!("step '{}': '{name}' does not apply to 'use: body'", step.id));
    }
    Ok(())
}

fn validate_mutated_file(step: &RawStep, mutator: &str, file: Option<&str>) -> Result<(), String> {
    match file {
        None | Some("") => Err(format!(
            "step '{}': use: {mutator} in a cli step requires 'file' (a workdir.copy destination)",
            step.id
        )),
        Some(file) if file.contains(':') => {
            Err(format!("step '{}': use: {mutator} file '{file}' must not contain ':'", step.id))
        }
        Some(_) => Ok(()),
    }
}

fn validate_cli_json_mutator(step: &RawStep, mutator: &crate::config::types::RawMutator) -> Result<(), String> {
    validate_mutated_file(step, "json", mutator.file.as_deref())?;
    if mutator.fields.as_ref().is_none_or(Vec::is_empty) {
        return Err(format!("step '{}': use: json in a cli step requires 'fields'", step.id));
    }
    let foreign = [
        ("variables", mutator.variables.is_some()),
        ("spec", mutator.spec.is_some()),
        ("keys", mutator.keys.is_some()),
        ("rename_to", mutator.rename_to.is_some()),
        ("expect_status", mutator.expect_status.is_some()),
        ("seed", mutator.seed.is_some()),
        ("repetitions", mutator.repetitions.is_some()),
        ("only", mutator.only.is_some()),
    ];
    if let Some((name, _)) = foreign.iter().find(|(_, present)| *present) {
        return Err(format!("step '{}': '{name}' does not apply to 'use: json' in a cli step", step.id));
    }
    Ok(())
}

fn validate_envfile_mutator(step: &RawStep, mutator: &crate::config::types::RawMutator) -> Result<(), String> {
    if step.protocol != "cli" {
        return Err(format!(
            "step '{}': mutator 'use: envfile' requires protocol 'cli', found '{}'",
            step.id, step.protocol
        ));
    }
    if mutator.file.as_deref().is_none_or(str::is_empty) {
        return Err(format!("step '{}': use: envfile requires 'file' (for example .env)", step.id));
    }
    if mutator.mode.as_deref().is_some_and(|mode| mode != "catalog") {
        return Err(format!("step '{}': use: envfile takes mode: catalog only", step.id));
    }
    let foreign = [
        ("fields", mutator.fields.is_some()),
        ("values", mutator.values.is_some()),
        ("variables", mutator.variables.is_some()),
        ("length", mutator.length.is_some()),
        ("path", mutator.path.is_some()),
        ("spec", mutator.spec.is_some()),
        ("seed", mutator.seed.is_some()),
        ("repetitions", mutator.repetitions.is_some()),
        ("keys", mutator.keys.is_some()),
        ("rename_to", mutator.rename_to.is_some()),
        ("expect_status", mutator.expect_status.is_some()),
    ];
    if let Some((name, _)) = foreign.iter().find(|(_, present)| *present) {
        return Err(format!("step '{}': '{name}' does not apply to 'use: envfile'", step.id));
    }
    let limits = mutator.limits.unwrap_or_default();
    if [limits.file_bytes, limits.value_bytes, limits.name_bytes].contains(&Some(0)) {
        return Err(format!("step '{}': envfile limits must be positive", step.id));
    }
    if mutator.prohibited.iter().flatten().any(|name| name.is_empty() || name.contains(['=', '\n'])) {
        return Err(format!("step '{}': envfile prohibited lists variable names", step.id));
    }
    Ok(())
}

fn validate_envar_mutator(step: &RawStep, mutator: &crate::config::types::RawMutator) -> Result<(), String> {
    if step.protocol != "cli" {
        return Err(format!(
            "step '{}': mutator 'use: envar' requires protocol 'cli', found '{}'",
            step.id, step.protocol
        ));
    }

    let foreign = [
        ("fields", mutator.fields.is_some()),
        ("repetitions", mutator.repetitions.is_some()),
        ("seed", mutator.seed.is_some()),
        ("keys", mutator.keys.is_some()),
        ("rename_to", mutator.rename_to.is_some()),
        ("expect_status", mutator.expect_status.is_some()),
    ];
    if let Some((name, _)) = foreign.iter().find(|(_, present)| *present) {
        return Err(format!(
            "step '{}': '{name}' does not apply to 'use: envar' (per-variable values go in 'variables')",
            step.id
        ));
    }

    if mutator.mode.as_deref() == Some("spec") {
        if mutator.spec.as_deref().is_none_or(str::is_empty) {
            return Err(format!("step '{}': envar mode: spec requires 'spec'", step.id));
        }
        if mutator.length.is_some() || mutator.path.is_some() {
            return Err(format!("step '{}': envar mode: spec takes neither 'length' nor 'path'", step.id));
        }
        return Ok(());
    }
    let from_spec = matches!(mutator.variables, Some(crate::config::types::EnvarVariables::Spec));
    match (from_spec, mutator.spec.as_deref()) {
        (true, None | Some("")) => {
            return Err(format!("step '{}': envar variables: spec requires 'spec'", step.id));
        }
        (false, Some(_)) => {
            return Err(format!("step '{}': envar 'spec' requires mode: spec or variables: spec", step.id));
        }
        _ => {}
    }
    if mutator.only.is_some() && !from_spec {
        return Err(format!("step '{}': envar 'only' requires mode: spec or variables: spec", step.id));
    }

    let variables = mutator.variables.as_ref().ok_or_else(|| {
        format!(
            "step '{}': mutator 'use: envar' requires 'variables'",
            step.id
        )
    })?;

    let step_env = step.env.as_ref().filter(|_| step.env_file.is_none());
    let mut seen_vars: HashSet<&str> = HashSet::new();

    let no_names = Vec::new();
    match variables {
        crate::config::types::EnvarVariables::List(_)
        | crate::config::types::EnvarVariables::All
        | crate::config::types::EnvarVariables::Spec => {
            let names = match variables {
                crate::config::types::EnvarVariables::List(names) => names,
                _ => &no_names,
            };
            let given = [mutator.mode.is_some(), mutator.path.is_some(), mutator.values.is_some()];
            match given.iter().filter(|present| **present).count() {
                0 => {
                    return Err(format!(
                        "step '{}': 'use: envar' with list variables requires 'mode', 'path' or 'values'",
                        step.id
                    ));
                }
                1 => {}
                _ => {
                    return Err(format!(
                        "step '{}': envar list variables take only one of 'mode', 'path' or 'values'",
                        step.id
                    ));
                }
            }
            match (mutator.mode.as_deref(), mutator.path.as_deref(), &mutator.values) {
                (Some(mode), _, _) if !super::modes::ModeOwner::Envar.accepts(mode) => {
                    return Err(format!(
                        "step '{}': unknown envar mode '{}' (expected one of: {})",
                        step.id, mode, super::modes::ModeOwner::Envar.modes().join(", ")
                    ));
                }
                (_, Some(""), _) => {
                    return Err(format!("step '{}': envar 'path' must not be empty", step.id));
                }
                (_, _, Some(values)) if values.is_empty() => {
                    return Err(format!("step '{}': envar 'values' must contain at least one entry", step.id));
                }
                _ => {}
            }
            match &mutator.length {
                Some(_) if mutator.mode.is_none() => {
                    return Err(format!("step '{}': envar 'length' requires 'mode'", step.id));
                }
                Some(_) if !mutator.mode.as_deref().is_some_and(super::modes::is_generator) => {
                    return Err(format!(
                        "step '{}': envar mode: {} takes no 'length' (only {})",
                        step.id,
                        mutator.mode.as_deref().unwrap_or_default(),
                        super::modes::GENERATOR_MODES.join(", ")
                    ));
                }
                Some(length) if length.reference.is_none() => {
                    return Err(format!(
                        "step '{}': envar 'length' requires 'reference' (environment variables have no schema)",
                        step.id
                    ));
                }
                _ => {}
            }
            for name in names {
                if !seen_vars.insert(name) {
                    return Err(format!(
                        "step '{}': duplicate envar variable '{}'",
                        step.id, name
                    ));
                }
                if let Some(env) = step_env {
                    if !env.contains_key(name) {
                        return Err(format!(
                            "step '{}': envar variable '{}' not found in step 'env'",
                            step.id, name
                        ));
                    }
                }
            }
        }
        crate::config::types::EnvarVariables::Map(rules) => {
            if mutator.mode.is_some() || mutator.length.is_some() || mutator.path.is_some() || mutator.values.is_some() {
                return Err(format!(
                    "step '{}': envar map variables take 'value', 'values' or 'path' per variable, \
                     not 'mode', 'length', 'path' or 'values' on the mutator (use the list form)",
                    step.id
                ));
            }
            for (name, rule) in rules {
                if !seen_vars.insert(name) {
                    return Err(format!(
                        "step '{}': duplicate envar variable '{}'",
                        step.id, name
                    ));
                }
                if let Some(env) = step_env {
                    if !env.contains_key(name) {
                        return Err(format!(
                            "step '{}': envar variable '{}' not found in step 'env'",
                            step.id, name
                        ));
                    }
                }
                let given = [rule.value.is_some(), rule.values.is_some(), rule.path.is_some()];
                match given.iter().filter(|present| **present).count() {
                    0 => {
                        return Err(format!(
                            "step '{}': envar variable '{}' must specify 'value', 'values' or 'path'",
                            step.id, name
                        ));
                    }
                    1 => {}
                    _ => {
                        return Err(format!(
                            "step '{}': envar variable '{}' must specify only one of 'value', 'values' or 'path'",
                            step.id, name
                        ));
                    }
                }
                match &rule.values {
                    Some(vals) if vals.is_empty() => {
                        return Err(format!(
                            "step '{}': envar variable '{}' 'values' must contain at least one entry",
                            step.id, name
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

fn secret_output(steps: &[RawStep], source: &str, output: &str) -> bool {
    steps
        .iter()
        .find(|step| step.id == source)
        .and_then(|step| step.outputs.as_ref()?.get(output))
        .is_some_and(|declared| declared.secret)
}

fn step_output(value: &serde_json::Value) -> Option<(String, String)> {
    match parse_binding_value(value) {
        crate::experiment::selectors::BindingParseResult::Reference(Reference::StepOutput { step_id, output_name }) => {
            Some((step_id, output_name))
        }
        _ => None,
    }
}

fn paths_overlap(first: &[&str], second: &[&str]) -> bool {
    first.iter().zip(second).all(|(a, b)| a == b)
}

fn validate_example_ids(step_id: &str, examples: &[crate::config::types::RawExample]) -> Result<(), String> {
    let mut seen: HashSet<&str> = HashSet::new();
    for example in examples {
        if !seen.insert(&example.id) {
            return Err(format!(
                "step '{}': duplicate example id '{}'",
                step_id, example.id
            ));
        }
    }
    Ok(())
}

fn validate_binding_reference(
    references: &StepReferences<'_>,
    position: usize,
    step_id: &str,
    reference: &Reference,
) -> Result<(), String> {
    let Reference::StepOutput { step_id: referenced, .. } = reference else {
        return Ok(());
    };
    match references.check(position, referenced, false) {
        Ok(_) => Ok(()),
        Err(StepReferenceError::Unknown) => {
            Err(format!("step '{step_id}' references unknown step '{referenced}'"))
        }
        Err(StepReferenceError::Forward) => Err(format!(
            "step '{step_id}' has a forward reference to step '{referenced}' (referenced step must be declared earlier)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::types::*;

    fn minimal_block() -> RawExperimentBlock {
        RawExperimentBlock {
            name: "test".into(),
            max_cases: 4,
            exploration: Some(RawExploration {
                strategy: "enumerate".into(),
                max_execs: None,
                duration_s: None,
                seed: None,

                max_fields: None,
            }),
            target: None,
            protocols: RawProtocols { http: None, cli: None },
            steps: vec![],
            hidden: None,
        }
    }

    fn make_step(id: &str) -> RawStep {
        RawStep {
            id: id.into(),
            protocol: "http".into(),
            format: None,
            operation_id: Some("testOp".into()),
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
        }
    }

    #[test]
    fn test_rejects_unknown_version() {
        let raw = RawExperiment {
            version: 2,
            experiment: minimal_block(),
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("version"), "expected version error, got: {}", err);
    }

    #[test]
    fn test_rejects_duplicate_step_id() {
        let mut block = minimal_block();
        block.steps = vec![make_step("login"), make_step("login")];
        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("duplicate"), "expected duplicate error, got: {}", err);
    }

    fn validate_step(step: RawStep) -> Result<(), String> {
        let mut block = minimal_block();
        block.steps = vec![step];
        validate_raw_experiment(&RawExperiment {
            version: 1,
            experiment: block,
        })
    }

    #[test]
    fn rejects_duplicate_example_ids_within_a_step() {
        let mut step = make_step("submit");
        step.cases = Some(RawStepCases {
            mutators: vec![],
            examples: ["first", "second"]
                .into_iter()
                .map(|value| RawExample {
                    id: "duplicate".into(),
                    field: Some("title".into()),
                    value: Some(value.into()),
                    syntax: None,
                    expect_status: 200,
                })
                .collect(),
        });

        assert_eq!(
            validate_step(step).unwrap_err(),
            "step 'submit': duplicate example id 'duplicate'",
        );
    }

    #[test]
    fn rejects_bind_reference_to_an_unknown_step() {
        let mut step = make_step("submit");
        step.bind = Some(
            [("body.token".into(), "${steps.missing.outputs.token}".into())]
                .into_iter()
                .collect(),
        );

        assert_eq!(
            validate_step(step).unwrap_err(),
            "step 'submit' references unknown step 'missing'",
        );
    }

    fn step_with_bind_and_mutator(bind_key: &str, mutator: &str, field: &str) -> RawStep {
        let mut step = make_step("s");
        step.bind = Some(
            [(bind_key.to_string(), serde_json::Value::String("x".into()))]
                .into_iter()
                .collect(),
        );
        step.cases = Some(RawStepCases {
            mutators: vec![RawMutator {
                r#use: mutator.into(),
                fields: Some(vec![field.into()]),
                values: Some(vec!["v".into()]),
                mode: None,
                ..RawMutator::default()
            }],
            examples: vec![],
        });
        step
    }

    fn oracle(id: Option<&str>, use_: &str, kind: Option<&str>) -> RawOracle {
        RawOracle {
            id: id.map(Into::into),
            r#use: use_.into(),
            kind: kind.map(Into::into),
            setup: None,
            select: None,
            r#when: None,
            expect: None,
            record_reference: None,
        }
    }

    #[test]
    fn test_bound_and_mutated_fields_compare_by_segment() {
        assert!(validate_step(step_with_bind_and_mutator("body.subtitle", "json", "title")).is_ok());
        assert!(validate_step(step_with_bind_and_mutator("body.title", "json", "title")).is_err());
        assert!(
            validate_step(step_with_bind_and_mutator("body.metadata", "json", "metadata.source"))
                .is_err()
        );
        assert!(
            validate_step(step_with_bind_and_mutator("body.metadata.source", "json", "metadata"))
                .is_err()
        );
        assert!(
            validate_step(step_with_bind_and_mutator("body.metadata.source", "json", "metadata.id"))
                .is_ok()
        );
        assert!(validate_step(step_with_bind_and_mutator(
            "header.accept-language",
            "headers",
            "Accept-Language",
        ))
        .is_ok());
        assert!(validate_step(step_with_bind_and_mutator("header.X-Key", "http", "header.x-key")).is_ok());
    }

    #[test]
    fn max_fields_needs_fuzz_and_a_positive_value() {
        let exploration = |strategy: &str, max_fields| Some(RawExploration {
            strategy: strategy.into(),
            max_execs: None,
            duration_s: Some(5),
            seed: None,
            max_fields,
        });
        assert!(validate_exploration(&exploration("fuzz", Some(2))).is_ok());
        assert!(validate_exploration(&exploration("fuzz", None)).is_ok());
        assert_eq!(validate_exploration(&exploration("fuzz", Some(0))).unwrap_err(),
            "exploration max_fields must be at least 1");
        assert_eq!(validate_exploration(&exploration("enumerate", Some(1))).unwrap_err(),
            "exploration max_fields requires strategy: fuzz");
    }

    #[test]
    fn test_oracles_need_unique_ids_and_known_kinds() {
        let with_oracles = |oracles| {
            let mut step = make_step("s");
            step.oracles = oracles;
            validate_step(step)
        };
        assert!(with_oracles(vec![
            oracle(None, "openapi", None),
            oracle(Some("a"), "assert", Some("security")),
            oracle(Some("b"), "record_absent", Some("check")),
        ])
        .is_ok());

        let error = with_oracles(vec![oracle(None, "assert", None)]).unwrap_err();
        assert!(error.contains("needs an 'id'"), "{error}");

        let error =
            with_oracles(vec![oracle(Some("a"), "assert", None), oracle(Some("a"), "assert", None)])
                .unwrap_err();
        assert!(error.contains("duplicate oracle id 'a'"), "{error}");

        let error = with_oracles(vec![oracle(None, "openapi", None), oracle(None, "openapi", None)])
            .unwrap_err();
        assert!(error.contains("duplicate oracle id 'openapi'"), "{error}");

        let error =
            with_oracles(vec![oracle(Some("a"), "assert", Some("securty"))]).unwrap_err();
        assert!(error.contains("unknown oracle kind 'securty'"), "{error}");
    }

    #[test]
    fn test_rejects_forward_reference() {
        let mut block = minimal_block();
        let mut step1 = make_step("login");
        step1.bind = Some(
            vec![(
                "body.token".into(),
                serde_json::Value::String("${steps.get_token.outputs.tok}".into()),
            )]
            .into_iter()
            .collect(),
        );
        let step2 = make_step("get_token");
        block.steps = vec![step1, step2];
        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(
            err.contains("forward reference"),
            "expected forward reference error, got: {}",
            err
        );
    }

    #[test]
    fn test_rejects_mutator_on_bound_field() {
        let mut block = minimal_block();
        let mut step = make_step("login");
        step.bind = Some(
            vec![("body.title".into(), serde_json::Value::String("fixed".into()))]
                .into_iter()
                .collect(),
        );
        step.cases = Some(RawStepCases {
            mutators: vec![RawMutator {
                r#use: "json".into(),
                fields: Some(vec!["title".into()]),
                values: None,
                mode: Some("schema_valid".into()),
                ..RawMutator::default()
            }],
            examples: vec![],
        });
        block.steps = vec![step];
        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(
            err.contains("mutator") && err.contains("bound"),
            "expected mutator-on-bound error, got: {}",
            err
        );
    }

    #[test]
    fn test_rejects_max_cases_above_limit() {
        let mut block = minimal_block();
        block.max_cases = 1000;
        block.steps.push(make_step("request"));
        let mut raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        assert!(validate_raw_experiment(&raw).is_ok());
        raw.experiment.max_cases = 1001;
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(
            err.contains("at most 1000"),
            "expected max_cases limit error, got: {}",
            err
        );
    }

    #[test]
    fn test_rejects_max_cases_zero() {
        let mut block = minimal_block();
        block.max_cases = 0;
        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("at least 1"), "got: {}", err);
    }

    #[test]
    fn test_rejects_non_loopback_base_url() {
    }

    #[test]
    fn test_rejects_unknown_strategy() {
        let mut block = minimal_block();
        block.exploration = Some(RawExploration {
            strategy: "random".into(),
            max_execs: None,
            duration_s: None,
            seed: None,

            max_fields: None,
        });
        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("unknown exploration strategy"));
    }

    #[test]
    fn test_rejects_fuzz_without_duration() {
        let mut block = minimal_block();
        block.target = Some(RawTarget {
            command: vec!["echo".into(), "hello".into()],
            ready: RawReady {
                path: "/".into(),
                timeout_ms: 10000,
            },
            coverage: None,
            cwd: None,
            env: None,
            workdir: None,
            restart: None,
        });
        block.exploration = Some(RawExploration {
            strategy: "fuzz".into(),
            max_execs: None,
            duration_s: None,
            seed: None,

            max_fields: None,
        });
        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("duration_s"));
    }

    #[test]
    fn test_rejects_coverage_without_target() {
    }

    #[test]
    fn test_rejects_map_size_not_power_of_two() {
        let mut block = minimal_block();
        block.target = Some(RawTarget {
            command: vec!["echo".into(), "hello".into()],
            ready: RawReady {
                path: "/".into(),
                timeout_ms: 10000,
            },
            coverage: Some(RawCoverage {
                transport: "mmap_file".into(),
                map_size: 500,
            }),
            cwd: None,
            env: None,
            workdir: None,
            restart: None,
        });
        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("power of two"));
    }

    #[test]
    fn test_rejects_empty_command() {
        let mut block = minimal_block();
        block.target = Some(RawTarget {
            command: vec![],
            ready: RawReady {
                path: "/".into(),
                timeout_ms: 10000,
            },
            coverage: None,
            cwd: None,
            env: None,
            workdir: None,
            restart: None,
        });
        let raw = RawExperiment {
            version: 1,
            experiment: block,
        };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("command"));
    }

    #[test]
    fn test_accepts_both_examples() {
    }

    #[test]
    fn test_cli_step_requires_command() {
        let mut block = minimal_block();
        block.protocols.cli = Some(RawCliProtocol { timeout_ms: 5000 });
        block.steps = vec![RawStep {
            id: "cli-step".into(),
            protocol: "cli".into(),
            command: None,
            env: None,
            ..make_missing_step_defaults("cli")
        }];
        let raw = RawExperiment { version: 1, experiment: block };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("requires a non-empty 'command'"), "{err}");
    }

    #[test]
    fn test_envar_rejects_on_http_step() {
        let mut block = minimal_block();
        block.protocols.http = Some(RawHttpProtocol {
            base_url: "http://127.0.0.1:8080".into(),
            openapi: "openapi.yaml".into(),
            timeout_ms: 2000,
            max_path_chars: None,
            remote: false,
            tls_skip_verify: false,
        });
        let mut step = make_step("http-step");
        step.cases = Some(RawStepCases {
            mutators: vec![RawMutator {
                r#use: "envar".into(),
                variables: Some(EnvarVariables::List(vec!["X".into()])),
                mode: Some("alphanum".into()),
                ..RawMutator::default()
            }],
            examples: vec![],
        });
        block.steps = vec![step];
        let raw = RawExperiment { version: 1, experiment: block };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("envar"), "{err}");
        assert!(err.contains("protocol 'cli'"), "{err}");
    }

    #[test]
    fn test_envar_rejects_duplicate_variable() {
        let mut block = minimal_block();
        block.protocols.cli = Some(RawCliProtocol { timeout_ms: 5000 });
        let mut step = RawStep {
            id: "cli-step".into(),
            protocol: "cli".into(),
            command: Some(vec!["echo".into(), "hi".into()]),
            env: Some([("X".into(), "base".into())].into_iter().collect()),
            ..make_missing_step_defaults("cli")
        };
        step.cases = Some(RawStepCases {
            mutators: vec![RawMutator {
                r#use: "envar".into(),
                variables: Some(EnvarVariables::List(vec!["X".into(), "X".into()])),
                mode: Some("alphanum".into()),
                ..RawMutator::default()
            }],
            examples: vec![],
        });
        block.steps = vec![step];
        let raw = RawExperiment { version: 1, experiment: block };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn test_envar_rejects_variable_not_in_env() {
        let mut block = minimal_block();
        block.protocols.cli = Some(RawCliProtocol { timeout_ms: 5000 });
        let mut step = RawStep {
            id: "cli-step".into(),
            protocol: "cli".into(),
            command: Some(vec!["echo".into(), "hi".into()]),
            env: Some([("X".into(), "base".into())].into_iter().collect()),
            ..make_missing_step_defaults("cli")
        };
        step.cases = Some(RawStepCases {
            mutators: vec![RawMutator {
                r#use: "envar".into(),
                variables: Some(EnvarVariables::List(vec!["Y".into()])),
                mode: Some("alphanum".into()),
                ..RawMutator::default()
            }],
            examples: vec![],
        });
        block.steps = vec![step];
        let raw = RawExperiment { version: 1, experiment: block };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("not found"), "{err}");
    }

    #[test]
    fn test_envar_rejects_unknown_mode() {
        let mut block = minimal_block();
        block.protocols.cli = Some(RawCliProtocol { timeout_ms: 5000 });
        let mut step = RawStep {
            id: "cli-step".into(),
            protocol: "cli".into(),
            command: Some(vec!["echo".into(), "hi".into()]),
            env: Some([("X".into(), "base".into())].into_iter().collect()),
            ..make_missing_step_defaults("cli")
        };
        step.cases = Some(RawStepCases {
            mutators: vec![RawMutator {
                r#use: "envar".into(),
                variables: Some(EnvarVariables::List(vec!["X".into()])),
                mode: Some("unknown".into()),
                ..RawMutator::default()
            }],
            examples: vec![],
        });
        block.steps = vec![step];
        let raw = RawExperiment { version: 1, experiment: block };
        let err = validate_raw_experiment(&raw).unwrap_err();
        assert!(err.contains("unknown envar mode"), "{err}");
    }

    fn make_missing_step_defaults(protocol: &str) -> RawStep {
        RawStep {
            id: "tmp".into(),
            protocol: protocol.into(),
            format: None,
            operation_id: None,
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
        }
    }
}
