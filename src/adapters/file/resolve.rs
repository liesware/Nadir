use crate::config::RawStep;
use crate::experiment::resolve::*;
use crate::experiment::types::{FileTarget, MutatorDecl, ProtocolKind, Step, StepTarget, TargetRestart};
use crate::formats::PayloadFormat;

pub(crate) fn resolve_step(raw_step: &RawStep, protocol_kind: ProtocolKind, context: &StepContext<'_>) -> Result<Step, ResolutionError> {
    let StepContext { experiment_dir, target, .. } = *context;
    let invalid = |detail: String| ResolutionError::UnsupportedConstruct { step_id: raw_step.id.clone(), detail };

    let foreign = [
        ("operation_id", raw_step.operation_id.is_some()),
        ("operation_path", raw_step.operation_path.is_some()),
        ("body_example", raw_step.body_example.is_some()),
        ("bind", raw_step.bind.is_some()),
        ("auth", raw_step.auth.is_some()),
        ("outputs", raw_step.outputs.is_some()),
        ("oracles", !raw_step.oracles.is_empty()),
        ("command", raw_step.command.is_some()),
        ("env", raw_step.env.is_some()),
        ("env_file", raw_step.env_file.is_some()),
        ("workdir", raw_step.workdir.is_some()),
        ("service", raw_step.service.is_some()),
        ("concurrent", raw_step.concurrent.is_some()),
        ("format", raw_step.format.is_some()),
        ("examples", raw_step.cases.as_ref().is_some_and(|cases| !cases.examples.is_empty())),
    ];
    if let Some((name, _)) = foreign.iter().find(|(_, present)| *present) {
        return Err(invalid(format!(
            "'{name}' does not apply to a file step: it only writes files; judge their effect in the steps after it"
        )));
    }
    let entries = raw_step.write.as_deref().unwrap_or_default();
    if entries.is_empty() {
        return Err(invalid("a file step requires write: [{from, to}, …]".into()));
    }
    match target {
        Some(target) if target.workdir_copy.is_some() && target.restart == TargetRestart::EachCase => {}
        _ => {
            return Err(invalid(
                "a file step writes into the target's working directory: it needs target.workdir and restart: each_case, so every case starts from the copied files".into(),
            ));
        }
    }
    let writes = resolve_workdir_copy(entries, experiment_dir, &[]).map_err(|detail| invalid(format!("write: {detail}")))?;

    let mut mutators = Vec::new();
    for raw in raw_step.cases.iter().flat_map(|cases| &cases.mutators) {
        if raw.expect.is_some() {
            return Err(invalid(
                "expect does not apply to a file step's mutators: a file step observes nothing; judge the effect in a later step".into(),
            ));
        }
        let mutator = match raw.r#use.as_str() {
            "json" => crate::adapters::files::resolve::resolve_file_json(raw_step, raw, experiment_dir),
            "body" => crate::adapters::files::resolve::resolve_file_body(raw_step, raw, experiment_dir),
            other => Err(format!("use: {other} does not apply to a file step (use: json or body with file)")),
        }
        .map_err(&invalid)?;
        if !matches!(mutator, MutatorDecl::Json { file: Some(_), .. } | MutatorDecl::Body { file: Some(_), .. }) {
            return Err(invalid("a file step's mutators need 'file': one of its write destinations".into()));
        }
        mutators.push(mutator);
    }

    Ok(Step {
        id: raw_step.id.clone(),
        protocol: protocol_kind,
        format: PayloadFormat::Json,
        target: StepTarget::File(FileTarget { writes, dir: experiment_dir.to_path_buf() }),
        bindings: Vec::new(),
        auth: None,
        outputs: Vec::new(),
        mutators,
        corpora: Vec::new(),
        key_mutators: Vec::new(),
        oracles: Vec::new(),
        examples: Vec::new(),
        print: raw_step.print.unwrap_or(false),
        debug: resolve_debug(raw_step)?,
        concurrency: None,
    })
}
