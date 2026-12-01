use crate::adapters::registry::{definition_named, names_where};
use std::collections::HashSet;

use crate::config::RawStep;

use crate::experiment::cli_command::CliCommand;
use crate::config::validate_timeout;

pub(crate) fn validate_cli_step(step: &RawStep) -> Result<(), String> {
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

pub(crate) fn validate_mutated_file(step: &RawStep, mutator: &str, file: Option<&str>) -> Result<(), String> {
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

pub(crate) fn validate_cli_json_mutator(step: &RawStep, mutator: &crate::config::RawMutator) -> Result<(), String> {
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

pub(crate) fn validate_envfile_mutator(step: &RawStep, mutator: &crate::config::RawMutator) -> Result<(), String> {
    if !definition_named(&step.protocol).is_some_and(|definition| definition.runs_processes) {
        return Err(format!(
            "step '{}': mutator 'use: envfile' requires protocol {}, found '{}'",
            step.id,
            names_where(|definition| definition.runs_processes, "'"),
            step.protocol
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

pub(crate) fn validate_envar_mutator(step: &RawStep, mutator: &crate::config::RawMutator) -> Result<(), String> {
    if !definition_named(&step.protocol).is_some_and(|definition| definition.runs_processes) {
        return Err(format!(
            "step '{}': mutator 'use: envar' requires protocol {}, found '{}'",
            step.id,
            names_where(|definition| definition.runs_processes, "'"),
            step.protocol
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
    let from_spec = matches!(mutator.variables, Some(crate::config::EnvarVariables::Spec));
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
        crate::config::EnvarVariables::List(_)
        | crate::config::EnvarVariables::All
        | crate::config::EnvarVariables::Spec => {
            let names = match variables {
                crate::config::EnvarVariables::List(names) => names,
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
                (Some(mode), _, _) if !crate::config::modes::ModeOwner::Envar.accepts(mode) => {
                    return Err(format!(
                        "step '{}': unknown envar mode '{}' (expected one of: {})",
                        step.id, mode, crate::config::modes::ModeOwner::Envar.modes().join(", ")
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
                Some(_) if !mutator.mode.as_deref().is_some_and(crate::config::modes::is_generator) => {
                    return Err(format!(
                        "step '{}': envar mode: {} takes no 'length' (only {})",
                        step.id,
                        mutator.mode.as_deref().unwrap_or_default(),
                        crate::config::modes::GENERATOR_MODES.join(", ")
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
        crate::config::EnvarVariables::Map(rules) => {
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
