use std::path::Path;

use serde_json::Value;

use crate::config::RawStep;
use crate::experiment::resolve::*;
use crate::experiment::types::{FieldSchema, MutatorDecl};

pub(crate) fn source_of(raw_step: &RawStep, mutator: &str, file: &str) -> Result<String, String> {
    let (entries, place): (Vec<&crate::config::RawCopy>, &str) = match &raw_step.write {
        Some(write) => (write.iter().collect(), "write"),
        None => (raw_step.workdir.iter().flat_map(|workdir| &workdir.copy).collect(), "workdir.copy"),
    };
    entries
        .into_iter()
        .find_map(|entry| match entry {
            crate::config::RawCopy::Same(path) if path == file => Some(path.clone()),
            crate::config::RawCopy::Renamed { from, to } if to == file => Some(from.clone()),
            _ => None,
        })
        .ok_or_else(|| format!("{mutator} '{file}' must be a destination of {place}"))
}

pub(crate) fn resolve_file_json(raw_step: &RawStep, raw: &crate::config::RawMutator, experiment_dir: &Path) -> Result<MutatorDecl, String> {
    use sha2::Digest;
    let file = raw.file.clone().ok_or_else(|| format!("use: json in a {} step requires 'file'", raw_step.protocol))?;
    let source = source_of(raw_step, "json file", &file)?;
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

pub(crate) fn resolve_file_body(raw_step: &RawStep, raw: &crate::config::RawMutator, experiment_dir: &Path) -> Result<MutatorDecl, String> {
    let file = raw.file.clone().ok_or_else(|| format!("use: body in a {} step requires 'file'", raw_step.protocol))?;
    let source = source_of(raw_step, "body file", &file)?;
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
