use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

use crate::formats::PayloadFormat;
use crate::adapters::http::contract::{self, ResolvedOperation};
use crate::config::modes::ModeOwner;
use crate::config::{
    RawStep, RawStepCases,
};
use crate::experiment::selectors::{
    self,
};
use crate::experiment::types::{
    HttpField, ProtocolKind, Binding, FieldSchema, ValueMode, MutatorDecl, Step,
};

use crate::experiment::resolve::*;
use crate::experiment::types::{HttpTarget, StepTarget};

pub(crate) fn check_layer(raw_step: &RawStep, protocol: ProtocolKind) -> Result<(), String> {
    let mutators = raw_step.cases.as_ref().map(|cases| cases.mutators.as_slice()).unwrap_or_default();
    let definition = protocol.definition();
    let name = definition.name;
    if definition.malform_only {
        if let Some(other) = mutators.iter().find(|mutator| mutator.r#use != "malform") {
            return Err(format!("protocol: {name} only takes use: malform, found use: {}", other.r#use));
        }
        if raw_step.cases.as_ref().is_some_and(|cases| !cases.examples.is_empty()) {
            return Err(format!("protocol: {name} does not take cases.examples"));
        }
        if raw_step.outputs.as_ref().is_some_and(|outputs| !outputs.is_empty()) {
            return Err(format!("protocol: {name} does not take outputs: a malformed response cannot feed other steps"));
        }
    } else if mutators.iter().any(|mutator| mutator.r#use == "malform") {
        return Err(format!(
            "use: malform requires protocol: {}",
            crate::adapters::registry::names_where(|protocol| protocol.malform_only, "")
        ));
    }
    Ok(())
}

pub(crate) fn resolve_mutators(
    raw_step: &RawStep,
    operation: &ResolvedOperation,
    format: PayloadFormat,
    path_methods: &[contract::HttpMethod],
    experiment_dir: &Path,
) -> Result<(Vec<MutatorDecl>, Vec<crate::mutation::text::Corpus>), ResolutionError> {
    let cases = match &raw_step.cases {
        Some(RawStepCases { mutators, .. }) => mutators,
        None => return Ok((Vec::new(), Vec::new())),
    };
    let invalid = |detail: String| ResolutionError::UnsupportedConstruct {
        step_id: raw_step.id.clone(),
        detail,
    };

    let mut result = Vec::new();
    let mut corpora = Vec::new();
    for raw in cases {
        let mutator = raw.r#use.as_str();
        if raw.keys.is_some() || raw.rename_to.is_some() {
            continue;
        }
        if raw.expect_status.is_some() {
            return Err(invalid("mutator expect_status requires keys and rename_to".into()));
        }
        if matches!(mutator, "file" | "file_fuzz") {
            let corpus = resolve_corpus(raw, operation, format, experiment_dir).map_err(invalid)?;
            corpora.push(corpus);
            continue;
        }
        if mutator == "body" {
            if !operation.takes_body_in(format) {
                return Err(invalid(format!("use: body requires an {} request body", format.media_type())));
            }
            let alphabet = body_alphabet(raw).map_err(invalid)?;
            let expect = resolve_mutator_expect(raw_step, raw).map_err(invalid)?;
            result.push(MutatorDecl::Body { alphabet, plan: body_plan(raw), byte_sizes: byte_sizes(raw), file: None, expect });
            continue;
        }
        if raw.repetitions.is_some() || raw.seed.is_some() {
            return Err(invalid("repetitions and seed are corpus options".into()));
        }
        if raw.path.is_some() && !matches!(mutator, "json" | "http") {
            return Err(invalid(format!("path is not an option of use: {mutator}")));
        }
        if raw.path.is_some() && (raw.mode.is_some() || raw.length.is_some()) {
            return Err(invalid("path takes no mode or length: each line of the file is a value".into()));
        }
        let lines = match raw.path.as_deref() {
            None => None,
            Some("") => return Err(invalid("path must not be empty".into())),
            Some(path) => {
                let (lines, sha256) = crate::mutation::text::load_value_lines(&experiment_dir.join(path), true)
                    .map_err(|error| invalid(format!("path '{path}': {error}")))?;
                Some(crate::experiment::types::ValueLines { path: path.to_owned(), sha256, lines })
            }
        };
        let owner = match mutator {
            "json" => Some(ModeOwner::Json),
            "http" => Some(ModeOwner::Http),
            _ => None,
        };
        if let (Some(owner), Some(other)) = (owner, raw.mode.as_deref()) {
            if !owner.accepts(other) {
                return Err(ResolutionError::InvalidMutatorMode {
                    step_id: raw_step.id.clone(),
                    mode: other.into(),
                    expected: owner.modes().join(", "),
                });
            }
        }
        if mutator == "headers" && (raw.mode.is_some() || raw.length.is_some()) {
            return Err(invalid(
                "use: headers only takes fields and values; use: http for modes and length".into(),
            ));
        }
        if raw.length.is_some()
            && (!matches!(mutator, "json" | "http") || !raw.mode.as_deref().is_some_and(crate::config::modes::is_generator))
        {
            let found = match raw.mode.as_deref() {
                Some(mode) => format!("use: {mutator}, mode: {mode}"),
                None => format!("use: {mutator} without mode"),
            };
            return Err(invalid(format!(
                "length requires use: json or http with mode: {} (found {found})",
                crate::config::modes::generator_list()
            )));
        }
        let decl = match raw.r#use.as_str() {
            "json" => {
                let default = if lines.is_some() { "file" } else { "edge_cases" };
                let mode = value_mode(raw, ModeSite::Body(operation), default).map_err(invalid)?;
                let fields = raw.fields.clone().unwrap_or_default();
                let body_schema = operation.request_body.as_ref().map(|body| &body.schema.0);
                let example = raw_step.body_example.as_ref().or(operation.request_body.as_ref().and_then(|body| body.example.as_ref()));
                let mut field_schemas = HashMap::new();
                for field in &fields {
                    check_list_field(field, body_schema, example).map_err(invalid)?;
                    match body_schema.and_then(|schema| field_schema(schema, field)) {
                        Some(found) => {
                            field_schemas.insert(field.clone(), found);
                        }
                        None if mode == ValueMode::Schema => {
                            return Err(invalid(format!(
                                "mode: schema needs field '{field}' in the request schema of '{}'",
                                operation.label()
                            )));
                        }
                        None => {}
                    }
                }
                MutatorDecl::Json {
                    fields: raw.fields.clone(),
                    mode,
                    values: raw.values.clone().unwrap_or_default(),
                    field_schemas,
                    lines,
                    file: None,
                    expect: resolve_mutator_expect(raw_step, raw).map_err(invalid)?,
                }
            }
            "http" | "headers" => {
                let mut decl = resolve_http_mutator(raw, operation, path_methods, lines).map_err(invalid)?;
                if let MutatorDecl::Http { expect, .. } = &mut decl {
                    *expect = resolve_mutator_expect(raw_step, raw).map_err(invalid)?;
                }
                decl
            }
            "malform" => resolve_malform(raw).map_err(invalid)?,
            _other => {
                return Err(ResolutionError::MissingMutatorType {
                    step_id: raw_step.id.clone(),
                });
            }
        };
        result.push(decl);
    }
    Ok((result, corpora))
}

pub(crate) fn resolve_http_mutator(
    raw: &crate::config::RawMutator,
    operation: &ResolvedOperation,
    path_methods: &[contract::HttpMethod],
    lines: Option<crate::experiment::types::ValueLines>,
) -> Result<MutatorDecl, String> {
    let legacy = raw.r#use == "headers";
    let raw_fields = raw.fields.as_deref().unwrap_or_default();
    if raw_fields.is_empty() {
        return Err(format!("use: {} requires fields", raw.r#use));
    }
    let mut fields = Vec::new();
    for raw_field in raw_fields {
        let field = if legacy {
            HttpField::Header(raw_field.clone())
        } else {
            HttpField::parse(raw_field).ok_or_else(|| {
                format!("http field '{raw_field}' must be method or start with header. or path.")
            })?
        };
        match &field {
            HttpField::Header(name) => {
                http::HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| format!("invalid header name '{name}'"))?;
            }
            HttpField::Path(name) => {
                if !operation.path_params.iter().any(|param| &param.name == name) {
                    return Err(format!(
                        "path parameter '{name}' is not in the path of '{}'",
                        operation.label()
                    ));
                }
            }
            HttpField::Method => {}
        }
        fields.push(field);
    }
    let has_method = fields.contains(&HttpField::Method);
    if has_method && fields.len() > 1 {
        return Err("the http field method goes in a mutator of its own".into());
    }
    let method_mode = raw.mode.as_deref().unwrap_or("values");
    if has_method && !matches!(method_mode, "methods" | "values") {
        return Err(format!("the http field method takes mode: methods or values (found mode: {method_mode})"));
    }
    if has_method && method_mode == "values" && raw.values.is_none() {
        return Err("the http field method takes mode: methods or values".into());
    }
    if !has_method && raw.mode.as_deref() == Some("methods") {
        return Err("mode: methods only applies to the http field method".into());
    }
    if has_method {
        if let Some(bad) = raw.values.iter().flatten().find(|value| value.as_str().and_then(contract::HttpMethod::parse).is_none()) {
            return Err(format!(
                "http method values must be one of GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS (found {bad}); malformed methods belong to use: malform"
            ));
        }
    }
    let methods = contract::HttpMethod::ALL.into_iter().filter(|method| !path_methods.contains(method)).collect();
    let default = match (legacy, &lines) {
        _ if has_method => method_mode,
        (true, _) => "values",
        (false, Some(_)) => "file",
        (false, None) => "edge_cases",
    };
    let mode = value_mode(raw, ModeSite::Http(operation), default)?;
    let mut field_schemas = HashMap::new();
    for field in &fields {
        match parameter_schema(operation, field) {
            Some(schema) => {
                field_schemas.insert(field.selector(), schema);
            }
            None if mode == ValueMode::Schema => {
                return Err(format!(
                    "mode: schema needs '{}' declared as a parameter of '{}'",
                    field.selector(),
                    operation.label()
                ));
            }
            None => {}
        }
    }
    let values = raw
        .values
        .iter()
        .flatten()
        .map(|value| match value {
            Value::String(text) => Ok(text.clone()),
            other => Err(format!("{} values must be strings, found {other}", raw.r#use)),
        })
        .collect::<Result<_, _>>()?;
    Ok(MutatorDecl::Http { fields, mode, values, field_schemas, lines, methods, expect: None })
}

pub(crate) fn resolve_malform(raw: &crate::config::RawMutator) -> Result<MutatorDecl, String> {
    use crate::adapters::http_raw::Malformation;
    match raw.mode.as_deref().unwrap_or("catalog") {
        "catalog" => {}
        "random" => return Err("malform mode: random is available in a later phase; use mode: catalog".into()),
        other => return Err(format!("unknown malform mode '{other}' (expected catalog)")),
    }
    if raw.fields.is_some() || raw.values.is_some() || raw.length.is_some() {
        return Err("use: malform takes only mode and only".into());
    }
    let malformations = match &raw.only {
        None => Malformation::ALL.to_vec(),
        Some(names) if names.is_empty() => return Err("malform only must list at least one name".into()),
        Some(names) => names
            .iter()
            .map(|name| {
                Malformation::from_name(name).ok_or_else(|| {
                    let known: Vec<&str> = Malformation::ALL.iter().map(|known| known.name()).collect();
                    format!("unknown malformation '{name}' (expected one of: {})", known.join(", "))
                })
            })
            .collect::<Result<_, _>>()?,
    };
    const MAX_SIZE: usize = 16 * 1024 * 1024;
    let mut sizes = crate::adapters::http_raw::MalformSizes::default();
    if let Some(raw_sizes) = raw.sizes {
        for (name, value, slot) in [
            ("uri", raw_sizes.uri, &mut sizes.uri),
            ("header", raw_sizes.header, &mut sizes.header),
            ("headers", raw_sizes.headers, &mut sizes.headers),
        ] {
            if let Some(value) = value {
                if value == 0 || value > MAX_SIZE {
                    return Err(format!("malform sizes.{name} must be between 1 and {MAX_SIZE}"));
                }
                *slot = value;
            }
        }
    }
    Ok(MutatorDecl::Malform { malformations, sizes })
}

pub(crate) fn parameter_schema(operation: &ResolvedOperation, field: &HttpField) -> Option<FieldSchema> {
    let param = match field {
        HttpField::Header(name) => operation
            .header_params
            .iter()
            .find(|param| param.name.eq_ignore_ascii_case(name)),
        HttpField::Path(name) => operation.path_params.iter().find(|param| &param.name == name),
        HttpField::Method => None,
    }?;
    let declared = param.schema_json.as_object().is_some_and(|schema| !schema.is_empty());
    declared.then(|| FieldSchema { schema: param.schema_json.clone(), required: param.required })
}

pub(crate) fn resolve_corpus(
    raw: &crate::config::RawMutator,
    operation: &ResolvedOperation,
    format: PayloadFormat,
    directory: &Path,
) -> Result<crate::mutation::text::Corpus, String> {
    let field = text_field(raw)?;
    if !operation.takes_body_in(format) {
        return Err(format!("corpus mutators require an {} request body", format.media_type()));
    }
    if raw.values.is_some() {
        return Err("corpus mutators read values from their file".into());
    }
    let path = raw.path.as_deref().filter(|path| !path.is_empty())
        .ok_or("corpus mutators require path")?;
    let repetitions = raw.repetitions.filter(|count| *count > 0)
        .ok_or("corpus mutators require positive repetitions")?;
    let generator = if raw.r#use == "file_fuzz" {
        let seed = raw.seed.filter(|seed| *seed != 0).ok_or("file_fuzz requires a nonzero seed")?;
        Some((resolve_text_generator(raw, operation)?, seed))
    } else {
        if raw.length.is_some() || raw.mode.is_some() || raw.seed.is_some() {
            return Err("file sends each line unchanged; generation options belong to file_fuzz".into());
        }
        None
    };
    crate::mutation::text::Corpus::load(&directory.join(path), field.into(), repetitions, generator)
        .map_err(|error| format!("corpus '{path}': {error}"))
}

pub(crate) fn is_list_key(key: &str) -> bool {
    key == "*" || key.parse::<usize>().is_ok()
}

pub(crate) fn schema_step<'a>(schema: &'a Value, key: &str) -> Option<&'a Value> {
    if is_list_key(key) {
        return (schema.get("type").and_then(Value::as_str) == Some("array")).then(|| schema.get("items")).flatten();
    }
    schema.get("properties")?.get(key)
}

pub(crate) fn field_schema(body_schema: &Value, path: &str) -> Option<FieldSchema> {
    let keys: Vec<&str> = path.split('.').collect();
    let (last, parents) = keys.split_last()?;
    let parent = parents.iter().try_fold(body_schema, |schema, key| schema_step(schema, key))?;
    let schema = schema_step(parent, last)?.clone();
    let required = is_list_key(last)
        || parent
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| required.iter().any(|name| name.as_str() == Some(*last)));
    Some(FieldSchema { schema, required })
}

pub(crate) fn check_list_field(field: &str, body_schema: Option<&Value>, example: Option<&Value>) -> Result<(), String> {
    let keys: Vec<&str> = field.split('.').collect();
    for (position, key) in keys.iter().enumerate().filter(|(_, key)| is_list_key(key)) {
        let prefix = keys[..position].join(".");
        let list_schema = body_schema.and_then(|schema| keys[..position].iter().try_fold(schema, |schema, key| schema_step(schema, key)));
        if body_schema.is_some() && list_schema.and_then(|schema| schema.get("type")).and_then(Value::as_str) != Some("array") {
            return Err(format!("'{field}': '{prefix}' is not a list in the request schema"));
        }
        let Some(found) = example.and_then(|example| crate::formats::json::get_path(example, &prefix)) else {
            continue;
        };
        let Some(items) = found.as_array() else {
            return Err(format!("'{field}': '{prefix}' is not a list in the body example"));
        };
        match key.parse::<usize>() {
            Err(_) if items.is_empty() => {
                return Err(format!("'{field}': the body example has no elements in '{prefix}', so '*' would change nothing"));
            }
            Ok(index) if index >= items.len() => {
                return Err(format!("'{field}': the body example has {} elements in '{prefix}'", items.len()));
            }
            _ => {}
        }
    }
    Ok(())
}

use crate::experiment::types::{ExampleAction, ExampleCase, JsonExample, JsonSyntaxFixture};

pub(crate) fn resolve_examples(
    raw_step: &RawStep,
    operation: &ResolvedOperation,
    format: PayloadFormat,
    bindings: &[Binding],
) -> Result<(Vec<ExampleCase>, Vec<crate::mutation::fuzz::KeyMutator>), ResolutionError> {
    let Some(cases) = &raw_step.cases else {
        return Ok((Vec::new(), Vec::new()));
    };
    let invalid = |detail| ResolutionError::UnsupportedConstruct {
        step_id: raw_step.id.clone(),
        detail,
    };
    let takes_body = operation.takes_body_in(format);
    let mut examples = Vec::new();
    let mut key_mutators = Vec::new();
    let mut seen_ids = HashSet::new();

    for raw in &cases.examples {
        let action = match (&raw.field, &raw.value, raw.syntax.as_deref()) {
            (Some(path), Some(value), None) => ExampleAction::Field {
                path: path.clone(),
                value: value.clone(),
            },
            (None, None, Some(syntax)) => {
                if format != PayloadFormat::Json || !takes_body || !(400..500).contains(&raw.expect_status) {
                    return Err(invalid(format!(
                        "syntax example '{}' requires a JSON request body and a 4xx expect_status",
                        raw.id,
                    )));
                }
                let fixture = match syntax {
                    "incomplete_object" => JsonSyntaxFixture::IncompleteObject,
                    "trailing_comma" => JsonSyntaxFixture::TrailingComma,
                    "leading_text" => JsonSyntaxFixture::LeadingText,
                    "trailing_text" => JsonSyntaxFixture::TrailingText,
                    _ => return Err(invalid(format!("unknown JSON syntax fixture '{syntax}'"))),
                };
                ExampleAction::Json(JsonExample::Syntax { fixture })
            }
            _ => return Err(invalid(format!(
                "example '{}' requires field and value, or syntax",
                raw.id,
            ))),
        };
        if !seen_ids.insert(raw.id.clone()) {
            return Err(invalid(format!("duplicate example id '{}'", raw.id)));
        }
        examples.push(ExampleCase { id: raw.id.clone(), action, expect_status: raw.expect_status });
    }

    for raw in &cases.mutators {
        if raw.keys.is_none() && raw.rename_to.is_none() {
            continue;
        }
        if raw.length.is_some() {
            return Err(invalid(
                "length does not apply to key renames (generated names have 4 to 24 characters)".into(),
            ));
        }
        if raw.r#use != "json" || raw.fields.is_some() || raw.values.is_some()
            || raw.path.is_some() || raw.repetitions.is_some() || raw.seed.is_some()
        {
            return Err(invalid("keys require a dedicated use: json mutator".into()));
        }
        if !takes_body {
            return Err(invalid(format!("key renames require an {} request body", format.media_type())));
        }
        let keys = raw.keys.as_deref().filter(|keys| !keys.is_empty())
            .ok_or_else(|| invalid("key renames require a nonempty keys list".into()))?;
        let expected = match raw.expect_status {
            Some(status) if !(100..=599).contains(&status) => {
                return Err(invalid("key renames require a valid expect_status".into()));
            }
            status => status,
        };
        let body = contract::request_body_with_example(operation, bindings, raw_step.body_example.as_ref());
        let ensure_unbound = |path: &str| {
            if bindings.iter().any(|binding| matches!(
                &binding.selector, selectors::InputSelector::BodyField(parts)
                    if parts.iter().zip(path.split('.')).all(|(bound, part)| bound == part)
            )) {
                return Err(invalid(format!("key rename overlaps bound path '{path}'")));
            }
            Ok(())
        };
        for key in keys {
            if key.split('.').any(str::is_empty) {
                return Err(invalid(format!("invalid key path '{key}'")));
            }
            ensure_unbound(key)?;
            let (parent, source) = match key.rsplit_once('.') {
                Some((path, source)) => (crate::formats::json::get_path(&body, path), source),
                None => (Some(&body), key.as_str()),
            };
            let object = parent.and_then(Value::as_object)
                .ok_or_else(|| invalid(format!("cannot rename '{key}': key parent is not an object")))?;
            if !object.contains_key(source) {
                return Err(invalid(format!("cannot rename '{key}': source key is missing")));
            }
            let Some(destinations) = &raw.rename_to else {
                use crate::mutation::text::{Alphabet, Transport};
                let generators = crate::config::modes::generator_list();
                let alphabet = match raw.mode.as_deref() {
                    Some(name) => Alphabet::parse(name, Transport::Text).ok_or_else(|| invalid(format!(
                        "generated key renames require mode: {generators} (found mode: {name})"
                    )))?,
                    None => return Err(invalid(format!(
                        "key renames need mode: {generators}, or rename_to with expect_status"
                    ))),
                };
                key_mutators.push(crate::mutation::fuzz::KeyMutator {
                    key: key.clone(),
                    alphabet,
                    sibling_names: object.keys().cloned().collect(),
                    expect_status: expected,
                });
                continue;
            };
            if raw.mode.is_some() || destinations.is_empty() {
                return Err(invalid("fixed rename_to requires a nonempty list and no mode".into()));
            }
            let expected = expected
                .ok_or_else(|| invalid("fixed renames require expect_status".into()))?;
            for destination in destinations {
                if destination.is_empty() || !destination.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
                }) {
                    return Err(invalid(format!("invalid rename destination '{destination}'")));
                }
                let destination_path = match key.rsplit_once('.') {
                    Some((parent, _)) => format!("{parent}.{destination}"),
                    None => destination.clone(),
                };
                ensure_unbound(&destination_path)?;
                if object.contains_key(destination) {
                    return Err(invalid(format!("cannot rename '{key}' to '{destination}': destination key already exists")));
                }
                let id = format!("rename:{key}->{destination}");
                if !seen_ids.insert(id.clone()) {
                    return Err(invalid(format!("duplicate example id '{id}'")));
                }
                examples.push(ExampleCase {
                    id,
                    action: ExampleAction::Json(JsonExample::Rename {
                        key: key.clone(),
                        destination: destination.clone(),
                    }),
                    expect_status: expected,
                });
            }
        }
    }
    Ok((examples, key_mutators))
}

pub(crate) fn resolve_step(raw_step: &RawStep, protocol_kind: ProtocolKind, context: &StepContext<'_>) -> Result<Step, ResolutionError> {
    let StepContext { protocols, contracts, references, position, experiment_dir, .. } = *context;
    let definition = protocol_kind.definition();
    let invalid = |detail| ResolutionError::UnsupportedConstruct {
        step_id: raw_step.id.clone(),
        detail,
    };
        let contract = definition
            .uses_openapi
            .then(|| protocols.http.as_ref().and_then(|http_cfg| contracts.get(http_cfg.openapi_path.as_str())))
            .flatten();

        let format = PayloadFormat::parse(raw_step.format.as_deref().unwrap_or("json")).map_err(&invalid)?;
        let (selector, operation) = match (&raw_step.operation_id, &raw_step.operation_path) {
            (Some(id), None) => (id, contract.and_then(|c| c.operation_by_id(id))),
            (None, Some(path)) => {
                let key = contract::parse_operation_path(path).ok_or_else(|| {
                    invalid(format!("invalid operation_path '{path}', expected /path.method"))
                })?;
                (path, contract.and_then(|c| c.operation(&key)))
            }
            _ => return Err(invalid("specify exactly one of operation_id and operation_path".into())),
        };
        let operation = operation.ok_or_else(|| ResolutionError::UnknownOperation {
            step_id: raw_step.id.clone(),
            protocol: raw_step.protocol.clone(),
            selector: selector.clone(),
        })?;

        if raw_step.body_example.is_some() && !operation.takes_body_in(format) {
            return Err(invalid(format!("body_example requires an {} request body", format.media_type())));
        }

        check_layer(raw_step, protocol_kind).map_err(invalid)?;
        if protocol_kind == ProtocolKind::HttpRaw
            && protocols.http.as_ref().is_some_and(|http| http.base_url.starts_with("https:"))
        {
            return Err(invalid("protocol: http_raw speaks plain HTTP; an https base_url comes with TLS support".into()));
        }

        if raw_step.auth.is_some() {
            let has_bearer = operation.security.iter().any(|s| s.scheme_name == "bearerAuth");
            if !has_bearer {
                return Err(ResolutionError::AuthOnUnsecuredOp {
                    step_id: raw_step.id.clone(),
                    operation_id: selector.clone(),
                });
            }
        }

        let bindings = resolve_bindings(raw_step, references, position)?;
        let concurrency = resolve_concurrency(raw_step, references, position)?;

        for parameter in &operation.path_params {
            if parameter.required && !bindings.iter().any(|binding| {
                matches!(&binding.selector, selectors::InputSelector::PathParam(name) if name == &parameter.name)
            }) {
                return Err(ResolutionError::MissingPathBinding {
                    step_id: raw_step.id.clone(),
                    parameter: parameter.name.clone(),
                });
            }
        }

        let auth = resolve_auth(raw_step, references, position)?;
        let outputs = resolve_outputs(raw_step)?;
        let oracles = resolve_oracles(raw_step, references, position)?;

        let path_methods = contract.map(|contract| contract.path_methods(&operation.path_template)).unwrap_or_default();
        let (mut mutators, corpora) = resolve_mutators(raw_step, operation, format, &path_methods, experiment_dir)?;
        crate::experiment::resolve::resolve_expect_references(&raw_step.id, &mut mutators, references, position)?;

        let mut declared_statuses: Vec<u16> = operation.responses.keys().copied().collect();
        declared_statuses.sort_unstable();

        let (examples, key_mutators) = resolve_examples(raw_step, operation, format, &bindings)?;

        let debug = resolve_debug(raw_step)?;

        Ok(Step {
            id: raw_step.id.clone(),
            protocol: protocol_kind,
            format,
            target: StepTarget::Http(HttpTarget {
                operation_key: operation.key(),
                body_example: raw_step.body_example.clone(),
                declared_statuses,
            }),
            bindings,
            auth,
            outputs,
            mutators,
            corpora,
            key_mutators,
            oracles,
            examples,
            print: raw_step.print.unwrap_or(false),
            debug,
            concurrency,
        })
}
