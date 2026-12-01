use serde_json::Value;
use url::Url;

use super::contract::ResolvedOperation;
use super::request::{build_step_request_with_example, ResolvedStepInput};
use crate::experiment::selectors::{InputSelector, Reference};
use crate::experiment::types::{
    Binding, BindingValue, CompositePart, ExampleAction, JsonExample, ValueMode,
    MutatorDecl, ReplacementValue, Step,
};
use crate::inspect::{percent_decode, RequestTemplate, RequestView};

pub(crate) fn request_template(
    operation: &ResolvedOperation,
    step: &Step,
    base_url: &Url,
) -> Option<RequestTemplate> {
    let mut bindings: Vec<Binding> = step
        .bindings
        .iter()
        .map(|binding| Binding {
            selector: binding.selector.clone(),
            value: BindingValue::Literal(placeholder_value(&binding.value)),
        })
        .collect();
    if let Some(auth) = &step.auth {
        bindings.push(Binding {
            selector: InputSelector::HeaderParam("Authorization".into()),
            value: BindingValue::Literal(Value::String(format!("Bearer {}", placeholder(&auth.bearer)))),
        });
    }

    let mut replacements = Vec::new();
    for mutator in &step.mutators {
        match mutator {
            MutatorDecl::Malform { .. } | MutatorDecl::EnvFile { .. } | MutatorDecl::Body { .. } => {}
            MutatorDecl::Envar { .. } => {}
            MutatorDecl::Json { fields, mode, .. } => {
                for field in fields.iter().flatten() {
                    let selector = format!("body.{field}");
                    let shown = match replacements.iter().position(|(existing, _)| *existing == selector) {
                        Some(index) => match replacements.remove(index).1 {
                            ReplacementValue::JsonString(previous) => {
                                format!("{}|{}}}}}", previous.trim_end_matches('}'), mode_name(mode))
                            }
                            _ => marker(mode_name(mode)),
                        },
                        None => marker(mode_name(mode)),
                    };
                    replacements.push((selector, ReplacementValue::JsonString(shown)));
                }
            }
            MutatorDecl::Http { fields, mode, .. } => {
                for field in fields {
                    let selector = field.selector();
                    let shown = match replacements.iter().position(|(existing, _)| *existing == selector) {
                        Some(index) => {
                            let (_, previous) = replacements.remove(index);
                            let previous = match previous {
                                ReplacementValue::HeaderAscii(text) | ReplacementValue::JsonString(text) => text,
                                _ => String::new(),
                            };
                            format!("{}|{}}}}}", previous.trim_end_matches('}'), mode_name(mode))
                        }
                        None => marker(mode_name(mode)),
                    };
                    let value = if field.is_header() {
                        ReplacementValue::HeaderAscii(shown)
                    } else {
                        ReplacementValue::JsonString(shown)
                    };
                    replacements.push((selector, value));
                }
            }
        }
    }
    for corpus in &step.corpora {
        let kind = if corpus.generator.is_some() { "file_fuzz" } else { "file" };
        replacements.push((format!("body.{}", corpus.field), ReplacementValue::JsonString(marker(kind))));
    }

    let request = build_step_request_with_example(
        operation,
        &bindings,
        &replacements,
        base_url,
        step.http().and_then(|http| http.body_example.as_ref()),
        step.format,
        None,
    )
    .ok()?;
    let mut view = request_view(&request);
    view.target = percent_decode(&view.target);
    if let Some(body) = view.body.take() {
        view.body = Some(rename_keys(step, body));
    }
    Some(RequestTemplate { step_id: step.id.clone(), request: view, notes: notes(step) })
}

pub(crate) fn request_view(request: &ResolvedStepInput) -> RequestView {
    let url = &request.url;
    let mut target = url.path().to_owned();
    if let Some(query) = url.query() {
        target.push('?');
        target.push_str(query);
    }
    let host = match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        _ => String::new(),
    };
    let mut headers = request.headers.clone();
    if let Some(content_type) = request.content_type.as_ref().filter(|_| !super::transport::has_content_type(&headers)) {
        headers.push(("Content-Type".into(), content_type.clone()));
    }
    RequestView { method: request.method.clone(), target, host, headers, body: request.body.clone(), raw: None }
}

fn rename_keys(step: &Step, body: Vec<u8>) -> Vec<u8> {
    if step.key_mutators.is_empty() {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let mut names = Vec::new();
    for (index, key) in step.key_mutators.iter().enumerate() {
        let unique = format!("__nadir_key_{index}__");
        if crate::formats::json::rename(&mut value, &key.key, &unique).is_ok() {
            names.push((unique, marker(key.alphabet.name())));
        }
    }
    let Ok(mut text) = serde_json::to_string(&value) else {
        return body;
    };
    for (unique, shown) in names {
        text = text.replace(&format!("\"{unique}\""), &format!("\"{shown}\""));
    }
    text.into_bytes()
}

fn notes(step: &Step) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(concurrency) = &step.concurrency {
        let mut keys: Vec<String> = concurrency.copies.iter().flatten().map(|binding| binding.selector.to_string()).collect();
        keys.sort();
        keys.dedup();
        let copies = concurrency.copies.len();
        let mut note = match keys.is_empty() {
            true => format!("concurrent: {copies} copies"),
            false => format!("concurrent: {copies} variants ({})", keys.join(", ")),
        };
        if let Some(group) = &concurrency.group {
            note.push_str(&format!(", group {group}"));
        }
        notes.push(note);
    }
    for mutator in &step.mutators {
        match mutator {
            MutatorDecl::EnvFile { .. } => {}
            MutatorDecl::Body { alphabet, plan, byte_sizes, .. } => {
                if let Some(plan) = plan {
                    notes.push(match plan {
                        crate::mutation::body::EditPlan::Mixed { max } => format!(
                            "body: random edits ({}, 1 to {max} per case: insert, delete, replace, duplicate)",
                            alphabet.name()
                        ),
                        crate::mutation::body::EditPlan::Flips(flips) => {
                            format!("body: {} ({})", flips.description("per case"), alphabet.name())
                        }
                    });
                }
                if let Some(sizes) = crate::mutation::body::sizes_description(byte_sizes) {
                    notes.push(format!("body: {sizes}"));
                }
            }
            MutatorDecl::Malform { malformations, sizes } => {
                let all = crate::adapters::http_raw::Malformation::ALL.len();
                notes.push(if malformations.len() == all {
                    format!("malform: catalog, {all} cases")
                } else {
                    let names: Vec<&str> = malformations.iter().map(|malformation| malformation.name()).collect();
                    format!("malform: catalog, {} cases: {}", names.len(), names.join(", "))
                });
                if *sizes != crate::adapters::http_raw::MalformSizes::default() {
                    notes.push(format!(
                        "malform sizes: uri {} bytes, header {} bytes, {} headers",
                        sizes.uri, sizes.header, sizes.headers
                    ));
                }
            }
            MutatorDecl::Envar { variables, .. } => {
                let names: Vec<&str> = variables.iter().map(|v| v.name.as_str()).collect();
                notes.push(format!("envar: {}", names.join(", ")));
            }
            MutatorDecl::Json { fields, mode, values, lines, .. } => {
                let fields = fields.as_deref().unwrap_or_default();
                if fields.is_empty() {
                    continue;
                }
                let mut note = format!("{}: {}", fields.join(", "), mode_name(mode));
                if let Some((below, above, max)) = text_bounds(mode) {
                    note.push_str(&format!(", length 0-{} or {}-{max}", below.saturating_sub(1), above + 1));
                }
                if let Some(count) = text_flips(mode) {
                    note.push_str(&format!(", {}", count.description(&flips_scope(step, fields.iter().map(|field| format!("body.{field}"))))));
                }
                if let Some(lines) = lines {
                    note.push_str(&format!(", {} lines from {}", lines.lines.len(), lines.path));
                }
                if !values.is_empty() {
                    note.push_str(&format!(", plus {} custom values", values.len()));
                }
                notes.push(note);
            }
            MutatorDecl::Http { fields, mode, values, lines, .. } => {
                let fields: Vec<String> = fields.iter().map(|field| field.selector()).collect();
                let mut note = format!("{}: {}", fields.join(", "), mode_name(mode));
                if let Some((below, above, max)) = text_bounds(mode) {
                    note.push_str(&format!(", length 0-{} or {}-{max}", below.saturating_sub(1), above + 1));
                }
                if let Some(count) = text_flips(mode) {
                    note.push_str(&format!(", {}", count.description(&flips_scope(step, fields.iter().cloned()))));
                }
                if let Some(lines) = lines {
                    note.push_str(&format!(", {} lines from {}", lines.lines.len(), lines.path));
                }
                if !values.is_empty() {
                    let label = if *mode == ValueMode::Values { "" } else { "plus " };
                    note.push_str(&format!(", {label}{} custom values", values.len()));
                }
                notes.push(note);
            }
        }
    }
    for corpus in &step.corpora {
        let kind = match &corpus.generator {
            Some((generator, _)) => format!("file_fuzz {}", generator.alphabet.name()),
            None => "file".into(),
        };
        notes.push(format!("{}: {kind}, {} lines", corpus.field, corpus.repetitions));
    }
    if !step.key_mutators.is_empty() {
        let keys: Vec<&str> = step.key_mutators.iter().map(|key| key.key.as_str()).collect();
        let mut note = format!(
            "keys {}: {}, one rename per case",
            keys.join(", "),
            step.key_mutators[0].alphabet.name()
        );
        if let Some(status) = step.key_mutators[0].expect_status {
            note.push_str(&format!(", expect {status}"));
        }
        notes.push(note);
    }
    for example in &step.examples {
        let what = match &example.action {
            ExampleAction::Field { path, .. } => format!("field {path}"),
            ExampleAction::Json(JsonExample::Rename { key, destination }) => {
                format!("rename {key} to {destination}")
            }
            ExampleAction::Json(JsonExample::Syntax { fixture }) => {
                format!("syntax {}", serde_json::to_value(fixture).ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default())
            }
            ExampleAction::Json(JsonExample::Edits { edits }) => format!("{} body edits", edits.len()),
        };
        notes.push(format!("example {}: {what}, expect {}", example.id, example.expect_status));
    }
    notes
}

pub(crate) fn mode_name(mode: &ValueMode) -> &'static str {
    match mode {
        ValueMode::EdgeCases => "edge_cases",
        ValueMode::Unconstrained => "unconstrained",
        ValueMode::Schema => "schema",
        ValueMode::Text(generator) => generator.alphabet.name(),
        ValueMode::Absent => "absent",
        ValueMode::Values => "values",
        ValueMode::Lines => "file",
        ValueMode::Methods => "methods",
    }
}

pub(crate) fn text_flips(mode: &ValueMode) -> Option<crate::mutation::text::FlipCount> {
    match mode {
        ValueMode::Text(generator) => generator.flips(),
        _ => None,
    }
}

pub(crate) fn text_bounds(mode: &ValueMode) -> Option<(usize, usize, usize)> {
    match mode {
        ValueMode::Text(generator) => generator.bounds(),
        _ => None,
    }
}

fn marker(name: &str) -> String {
    format!("{{{{{name}}}}}")
}

fn placeholder(reference: &Reference) -> String {
    match reference {
        Reference::Env { name, .. } => marker(&format!("env.{name}")),
        Reference::CaseId => marker("case.id"),
        Reference::StepOutput { step_id, output_name } => {
            marker(&format!("steps.{step_id}.outputs.{output_name}"))
        }
        Reference::TargetPort => marker("target.port"),
    }
}

fn placeholder_value(value: &BindingValue) -> Value {
    match value {
        BindingValue::Literal(value) => value.clone(),
        BindingValue::Reference(reference) => Value::String(placeholder(reference)),
        BindingValue::Composite(parts) => Value::String(
            parts
                .iter()
                .map(|part| match part {
                    CompositePart::Literal(text) => text.clone(),
                    CompositePart::Reference(reference) => placeholder(reference),
                })
                .collect(),
        ),
    }
}

fn flips_scope(step: &Step, selectors: impl Iterator<Item = String>) -> String {
    let sources: Vec<Option<String>> = selectors
        .map(|selector| step.output_source(&selector).map(ToString::to_string))
        .collect();
    match sources.as_slice() {
        [Some(source)] => format!("of the value from {source}"),
        many if many.iter().any(Option::is_some) => "of the original, or of the value from the previous step".into(),
        _ => "of the original".into(),
    }
}
