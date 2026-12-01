use super::*;

pub(crate) fn resolve_target(
    block: &RawExperimentBlock,
    experiment_dir: &Path,
) -> Result<Option<TargetConfig>, ResolutionError> {
    let raw_target = match &block.target {
        Some(t) => t,
        None => return Ok(None),
    };

    let values = raw_target
        .command
        .iter()
        .map(|value| ("command".to_string(), value))
        .chain(raw_target.env.iter().flatten().map(|(key, value)| (format!("env.{key}"), value)));
    for (field, value) in values {
        let references = match selectors::parse_binding_value(&Value::String(value.clone())) {
            selectors::BindingParseResult::Error(error) => {
                return Err(ResolutionError::InvalidTarget {
                    field,
                    detail: error.to_string(),
                })
            }
            selectors::BindingParseResult::Reference(reference) => vec![reference],
            selectors::BindingParseResult::Composite(parts) => parts
                .into_iter()
                .filter_map(|part| match part {
                    CompositePart::Reference(reference) => Some(reference),
                    CompositePart::Literal(_) => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        if let Some(reference) = references
            .iter()
            .find(|reference| !matches!(reference, Reference::Env { .. } | Reference::TargetPort))
        {
            return Err(ResolutionError::InvalidTarget {
                field,
                detail: format!("{reference} is not available here; use ${{target.port}} or ${{env.NAME}}"),
            });
        }
    }

    let coverage = raw_target.coverage.as_ref().map(|c| {
        let transport = match c.transport.as_str() {
            "mmap_file" => CoverageTransport::MmapFile,
            "afl_shm" => CoverageTransport::AflShm,
            _ => CoverageTransport::MmapFile,
        };
        CoverageConfig {
            transport,
            map_size: c.map_size,
        }
    });

    let invalid = |field: &str, detail: String| ResolutionError::InvalidTarget { field: field.into(), detail };
    let (workdir_copy, workdir_program_files) = match &raw_target.workdir {
        Some(_) if raw_target.cwd.is_some() => {
            return Err(invalid("workdir", "cannot be combined with target.cwd: both say where the process runs".into()));
        }
        Some(workdir) => {
            let copies = resolve_workdir_copy(&workdir.copy, experiment_dir, &[])
                .map_err(|detail| invalid("workdir.copy", detail))?;
            let mut program_files = Vec::new();
            for file in &workdir.program_files {
                let destination = normalize_copy_destination(file).map_err(|detail| invalid("workdir.program_files", detail))?;
                let Some((_, name)) = copies.iter().find(|(_, to)| {
                    normalize_copy_destination(to).is_ok_and(|path| path == destination)
                }) else {
                    return Err(invalid("workdir.program_files", format!("'{file}' must be a destination of workdir.copy")));
                };
                if program_files.contains(name) {
                    return Err(invalid("workdir.program_files", format!("'{file}' is listed twice")));
                }
                program_files.push(name.clone());
            }
            (Some(copies), program_files)
        }
        None => (None, Vec::new()),
    };
    let restart = match raw_target.restart.as_deref() {
        None | Some("each_run") => TargetRestart::EachRun,
        Some("each_case") if raw_target.workdir.is_none() => {
            return Err(invalid("restart", "each_case needs target.workdir, so every case starts from a fresh copy".into()));
        }
        Some("each_case") => TargetRestart::EachCase,
        Some(other) => return Err(invalid("restart", format!("'{other}' is unknown (expected each_run or each_case)"))),
    };

    Ok(Some(TargetConfig {
        command: raw_target.command.clone(),
        ready: ReadyConfig {
            path: raw_target.ready.path.clone(),
            timeout_ms: raw_target.ready.timeout_ms,
        },
        coverage,
        cwd: raw_target.cwd.clone(),
        env: raw_target.env.clone().unwrap_or_default(),
        workdir_copy,
        workdir_program_files,
        restart,
    }))
}

pub(crate) fn normalize_copy_destination(to: &str) -> Result<std::path::PathBuf, String> {
    use std::path::{Component, PathBuf};

    let invalid = || format!("'{to}' must be a relative path without '..' that names a file");
    let mut normalized = PathBuf::new();
    for component in Path::new(to).components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            _ => return Err(invalid()),
        }
    }
    if normalized.as_os_str().is_empty() || to.ends_with('/') || to.ends_with("/.") {
        return Err(invalid());
    }
    Ok(normalized)
}

pub(crate) fn resolve_workdir_copy(
    entries: &[crate::config::RawCopy],
    experiment_dir: &Path,
    reserved: &[&str],
) -> Result<Vec<(String, String)>, String> {
    use std::collections::BTreeMap;

    let mut destinations = BTreeMap::new();
    let copies = entries
        .iter()
        .map(|entry| {
            let (from, to) = match entry {
                crate::config::RawCopy::Same(path) => (path.clone(), path.clone()),
                crate::config::RawCopy::Renamed { from, to } => (from.clone(), to.clone()),
            };
            if !experiment_dir.join(&from).is_file() {
                return Err(format!("'{from}' is not a file next to the experiment"));
            }
            let normalized = normalize_copy_destination(&to)?;
            if reserved.iter().any(|name| normalized == Path::new(name)) {
                return Err(format!("'{to}' is reserved: Nadir writes that file into the workdir itself"));
            }
            if let Some(previous) = destinations.insert(normalized, to.clone()) {
                return Err(format!("destinations '{previous}' and '{to}' refer to the same file"));
            }
            Ok((from, to))
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (path, destination) in &destinations {
        if let Some(parent) = path.ancestors().skip(1).find_map(|path| destinations.get(path)) {
            return Err(format!(
                "destination '{parent}' is a file and cannot contain destination '{destination}'"
            ));
        }
    }
    Ok(copies)
}
