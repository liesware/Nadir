use super::*;

pub(crate) fn check_concurrent_protocol(raw_step: &RawStep) -> Result<(), String> {
    if raw_step.concurrent.is_none()
        || definition_named(&raw_step.protocol).is_some_and(|definition| definition.concurrent)
    {
        return Ok(());
    }
    Err(format!(
        "concurrent needs protocol: {} (found {})",
        names_where(|definition| definition.concurrent, ""),
        raw_step.protocol
    ))
}

pub(crate) fn resolve_debug(raw_step: &RawStep) -> Result<Option<DebugMode>, ResolutionError> {
    Ok(match &raw_step.debug {
            None | Some(crate::config::RawDebug::Enabled(false)) => None,
            Some(crate::config::RawDebug::Enabled(true)) => Some(DebugMode::Manual),
            Some(crate::config::RawDebug::Auto(auto)) => {
                if !(1..=MAX_DEBUG_AUTO_S).contains(&auto.auto) {
                    return Err(ResolutionError::UnsupportedConstruct {
                        step_id: raw_step.id.clone(),
                        detail: format!("debug.auto must be between 1 and {MAX_DEBUG_AUTO_S} seconds"),
                    });
                }
                Some(DebugMode::Auto(std::time::Duration::from_secs(u64::from(auto.auto))))
            }
        })
}

pub(crate) fn resolve_bindings(
    raw_step: &RawStep,
    references: &StepReferences<'_>,
    position: usize,
) -> Result<Vec<Binding>, ResolutionError> {
    match &raw_step.bind {
        Some(bind_map) => resolve_bind_map(raw_step, bind_map, references, position),
        None => Ok(Vec::new()),
    }
}

pub(crate) fn resolve_concurrency(
    raw_step: &RawStep,
    references: &StepReferences<'_>,
    position: usize,
) -> Result<Option<Concurrency>, ResolutionError> {
    let Some(raw) = &raw_step.concurrent else {
        return Ok(None);
    };
    let invalid = |detail: String| ResolutionError::UnsupportedConstruct { step_id: raw_step.id.clone(), detail };
    if raw_step.debug.is_some() {
        return Err(invalid("concurrent steps cannot use debug: inspection pauses one request at a time".into()));
    }
    let copies = match (raw.copies, &raw.variants) {
        (Some(_), Some(_)) => return Err(invalid("concurrent takes copies or variants, not both".into())),
        (Some(count), None) if !(2..=Concurrency::MAX_COPIES as u32).contains(&count) => {
            return Err(invalid(format!("concurrent.copies must be between 2 and {} (found {count})", Concurrency::MAX_COPIES)));
        }
        (Some(count), None) => vec![Vec::new(); count as usize],
        (None, Some(variants)) if variants.is_empty() || variants.len() > Concurrency::MAX_COPIES => {
            return Err(invalid(format!("concurrent.variants takes 1 to {} entries", Concurrency::MAX_COPIES)));
        }
        (None, Some(variants)) => variants
            .iter()
            .map(|variant| resolve_bind_map(raw_step, variant, references, position))
            .collect::<Result<_, _>>()?,
        (None, None) if raw.group.is_some() => vec![Vec::new()],
        (None, None) => return Err(invalid("concurrent needs copies, variants or group".into())),
    };
    if copies.len() > 1 {
        let single = raw_step
            .outputs
            .iter()
            .flatten()
            .find(|(_, output)| !selectors::parse_output_source(&output.from).is_ok_and(|source| source.reads_each_copy()));
        if let Some((name, output)) = single {
            return Err(invalid(format!(
                "outputs.{name}.from: '{}' is ambiguous with several copies; use responses[*].…",
                output.from
            )));
        }
    }
    if raw.group.as_deref().is_some_and(str::is_empty) {
        return Err(invalid("concurrent.group must not be empty".into()));
    }
    Ok(Some(Concurrency { copies, group: raw.group.clone() }))
}

pub(crate) fn check_concurrent_groups(steps: &[Step]) -> Result<(), ResolutionError> {
    fn group_of(step: &Step) -> Option<&str> {
        step.concurrency.as_ref()?.group.as_deref()
    }

    let mut seen = HashSet::new();
    for group in steps.chunk_by(|left, right| group_of(left) == group_of(right)) {
        let Some(name) = group_of(&group[0]) else { continue };
        let invalid = |detail| ResolutionError::UnsupportedConstruct {
            step_id: group[0].id.clone(),
            detail,
        };
        if !seen.insert(name) {
            return Err(invalid(format!("concurrent group '{name}' must be made of consecutive steps")));
        }
        let copies: usize = group.iter().map(|step| step.copy_overrides().count()).sum();
        if copies > Concurrency::MAX_COPIES {
            return Err(invalid(format!(
                "concurrent group '{name}' has {copies} copies, maximum is {}",
                Concurrency::MAX_COPIES,
            )));
        }

        let members: HashSet<_> = group.iter().map(|step| step.id.as_str()).collect();
        for step in group {
            let referenced = step.copy_overrides()
                .flat_map(|copy| step.input_references(copy))
                .find_map(|reference| match reference {
                    Reference::StepOutput { step_id, .. } if members.contains(step_id.as_str()) => Some(step_id),
                    _ => None,
                });
            if let Some(other) = referenced {
                return Err(ResolutionError::UnsupportedConstruct {
                    step_id: step.id.clone(),
                    detail: format!("step '{other}' is in the same concurrent group '{name}', so its outputs do not exist yet"),
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn resolve_bind_map(
    raw_step: &RawStep,
    bind_map: &HashMap<String, Value>,
    references: &StepReferences<'_>,
    position: usize,
) -> Result<Vec<Binding>, ResolutionError> {
    let mut bindings = Vec::new();
    for (key, value) in bind_map {
        let selector = selectors::parse_input_selector(key).map_err(|e| {
            ResolutionError::UnknownSelector {
                step_id: raw_step.id.clone(),
                selector: e,
            }
        })?;

        let binding_value = selectors::parse_binding_value(value)
            .into_binding_value()
            .map_err(|error| ResolutionError::UnsupportedConstruct {
                step_id: raw_step.id.clone(),
                detail: format!("invalid reference in binding '{key}': {error}"),
            })?;
        for reference in binding_value.references() {
            validate_reference(&raw_step.id, reference, references, position)?;
        }

        bindings.push(Binding {
            selector,
            value: binding_value,
        });
    }

    Ok(bindings)
}

pub(crate) fn resolve_auth(
    raw_step: &RawStep,
    references: &StepReferences<'_>,
    position: usize,
) -> Result<Option<AuthConfig>, ResolutionError> {
    let raw_auth = match &raw_step.auth {
        Some(a) => a,
        None => return Ok(None),
    };

    let ref_str = &raw_auth.bearer;
    let parsed = selectors::parse_reference(ref_str);

    match parsed {
        Some(Ok(r)) => {
            validate_reference(&raw_step.id, &r, references, position)?;
            Ok(Some(AuthConfig { bearer: r }))
        }
        Some(Err(e)) => Err(ResolutionError::UnsupportedConstruct {
            step_id: raw_step.id.clone(),
            detail: format!("invalid auth reference: {}", e),
        }),
        None => Err(ResolutionError::UnsupportedConstruct {
            step_id: raw_step.id.clone(),
            detail: format!(
                "auth.bearer must be a reference, got: '{}'",
                ref_str
            ),
        }),
    }
}

pub(crate) fn resolve_outputs(
    raw_step: &RawStep,
) -> Result<Vec<OutputDecl>, ResolutionError> {
    let outputs_map = match &raw_step.outputs {
        Some(m) => m,
        None => return Ok(Vec::new()),
    };

    let mut outputs = Vec::new();
    for (name, raw_output) in outputs_map {
        let from = output_source(raw_step, &raw_output.from)
            .map_err(|error| ResolutionError::UnsupportedConstruct {
                step_id: raw_step.id.clone(),
                detail: format!("outputs.{name}.from: {error}"),
            })?;

        let when_status = output_status_filter(&raw_step.protocol, name, raw_output)
            .map_err(|detail| ResolutionError::UnsupportedConstruct {
                step_id: raw_step.id.clone(),
                detail,
            })?;

        outputs.push(OutputDecl {
            name: name.clone(),
            from,
            when_status,
            secret: raw_output.secret,
        });
    }

    Ok(outputs)
}

pub(crate) fn output_source(step: &RawStep, source: &str) -> Result<OutputSource, String> {
    match selectors::parse_output_source(source)? {
        OutputSource::Request(_)
            if !definition_named(&step.protocol).is_some_and(|definition| definition.exposes_request) =>
        {
            Err(format!(
                "selector '{source}' needs an {} step; step '{}' uses protocol '{}'",
                names_where(|definition| definition.exposes_request, ""),
                step.id,
                step.protocol
            ))
        }
        OutputSource::Response(selector) => {
            check_observation_protocol(step, &selector, source)?;
            Ok(OutputSource::Response(selector))
        }
        request => Ok(request),
    }
}

pub(crate) fn check_observation_protocol(
    step: &RawStep,
    selector: &ObservationSelector,
    source: &str,
) -> Result<(), String> {
    if let ObservationSelector::Copies(inner) = selector {
        if step.concurrent.is_none() {
            return Err(format!("selector '{source}' needs step '{}' to be concurrent", step.id));
        }
        return check_observation_protocol(step, inner, source);
    }
    let compatible = selector.observes().is_some_and(|observes| {
        definition_named(&step.protocol).is_some_and(|definition| definition.observes == observes)
    });
    if !compatible {
        return Err(format!(
            "selector '{source}' is incompatible with protocol '{}' of step '{}'",
            step.protocol, step.id
        ));
    }
    Ok(())
}

pub(crate) fn local_observation_selector(step: &RawStep, source: &str) -> Result<ObservationSelector, String> {
    let selector = selectors::parse_local_observation_selector(source)?;
    check_observation_protocol(step, &selector, source)?;
    Ok(selector)
}

pub(crate) fn reference_error(error: StepReferenceError, step: &str, referenced: &str) -> ResolutionError {
    let step_id = step.to_owned();
    let referenced_step = referenced.to_owned();
    match error {
        StepReferenceError::Unknown => ResolutionError::UnknownStepReference { step_id, referenced_step },
        StepReferenceError::Forward => ResolutionError::ForwardReference { step_id, referenced_step },
    }
}

pub(crate) fn validate_reference(
    step_id: &str,
    reference: &Reference,
    references: &StepReferences<'_>,
    position: usize,
) -> Result<(), ResolutionError> {
    let Reference::StepOutput { step_id: referenced, output_name } = reference else {
        return Ok(());
    };
    validate_output(step_id, referenced, output_name, references, position, false)
}

pub(crate) fn validate_output(
    step_id: &str,
    referenced: &str,
    output_name: &str,
    references: &StepReferences<'_>,
    position: usize,
    allow_current: bool,
) -> Result<(), ResolutionError> {
    references.check(position, referenced, allow_current)
        .map_err(|error| reference_error(error, step_id, referenced))?;
    if !references.declares_output(referenced, output_name) {
        return Err(ResolutionError::MissingOutput {
            step_id: step_id.to_owned(),
            ref_step: referenced.to_owned(),
            output_name: output_name.to_owned(),
        });
    }
    Ok(())
}
