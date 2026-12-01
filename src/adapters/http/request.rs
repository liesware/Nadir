use serde_json::Value;
use url::Url;

use super::contract::{request_body_with_example, ResolvedOperation};
use crate::formats::{json, PayloadFormat};
use crate::experiment::types::{Binding, BindingValue, CompositePart, JsonExample};

#[derive(Debug, Clone)]
pub struct ResolvedStepInput {
    pub url: Url,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub content_type: Option<String>,
    pub(crate) sent: crate::observation::SentRequest,
}

pub(crate) fn request_diagnostic(
    operation: &ResolvedOperation,
    request: Option<&ResolvedStepInput>,
) -> crate::execution::diagnostic::RequestDiagnostic {
    use crate::execution::diagnostic::{BodyShape, RequestDiagnostic};

    let content_type = request.and_then(|request| {
        let media_type = request.headers.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str())
            .or(request.content_type.as_deref())?;
        media_type.split(';').next()
            .filter(|value| value.trim().eq_ignore_ascii_case("application/json"))
            .map(|_| "application/json")
    });
    let body = request.and_then(|request| request.body.as_deref());
    let body_shape = body
        .filter(|bytes| content_type.is_some() && bytes.len() <= 16 * 1024)
        .and_then(|bytes| json::decode(bytes).ok())
        .map(|value| match value {
            Value::Object(_) => BodyShape::Object,
            Value::Array(_) => BodyShape::Array,
            Value::String(_) => BodyShape::String,
            Value::Number(_) => BodyShape::Number,
            Value::Bool(_) => BodyShape::Boolean,
            Value::Null => BodyShape::Null,
        });
    RequestDiagnostic {
        method: operation.method.as_str(),
        path_template: operation.path_template.split(['?', '#']).next().unwrap_or_default().into(),
        content_type,
        body_size_bytes: request.map(|_| body.map_or(0, <[u8]>::len)),
        body_shape,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InputBuildError {
    #[error("unsupported content type: {0}")]
    UnsupportedContentType(String),
    #[error("required field '{field}' has no example, default, or binding")]
    UnresolvedRequiredField { field: String },
    #[error("binding targets unknown field: {0}")]
    UnknownBindingTarget(String),
    #[error("URL construction failed: {0}")]
    UrlError(String),
    #[error("JSON serialization failed: {0}")]
    JsonError(#[from] serde_json::Error),
    #[error("JSON key rename failed: {0}")]
    JsonRename(&'static str),
    #[error("'{selector}' has no value to edit (its bind to a previous step's output did not resolve)")]
    NothingToEdit { selector: String },
    #[error("'{selector}' is not in this case's body (no list element there to change)")]
    NowhereToWrite { selector: String },
}

pub use crate::experiment::types::ReplacementValue;

fn mutates_content_type(replacements: &[(String, ReplacementValue)]) -> bool {
    replacements.iter().any(|(selector, _)| {
        selector.strip_prefix("header.").is_some_and(|name| name.eq_ignore_ascii_case("content-type"))
    })
}

pub fn build_step_request(
    operation: &ResolvedOperation,
    bindings: &[Binding],
    replacements: &[(String, ReplacementValue)],
    base_url: &Url,
) -> Result<ResolvedStepInput, InputBuildError> {
    build_step_request_with_example(operation, bindings, replacements, base_url, None, PayloadFormat::Json, None)
}

pub(crate) fn build_step_request_with_example(
    operation: &ResolvedOperation,
    bindings: &[Binding],
    replacements: &[(String, ReplacementValue)],
    base_url: &Url,
    example: Option<&Value>,
    format: PayloadFormat,
    json_example: Option<&JsonExample>,
) -> Result<ResolvedStepInput, InputBuildError> {
    let (url, path) = build_url(operation, bindings, replacements, base_url)?;
    let mut headers = build_headers(operation, bindings, replacements, format)?;
    let mut sent_body = None;
    let (body_bytes, content_type) = match json_example {
        Some(JsonExample::Syntax { fixture }) => {
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
            headers.push(("Content-Type".into(), format.media_type().into()));
            (Some(fixture.bytes().to_vec()), Some(format.media_type().into()))
        }
        _ => {
            let baseline = request_body_with_example(operation, bindings, example);
            let mut body = apply_replacements(baseline, replacements)?;
            if let Some(JsonExample::Rename { key, destination }) = json_example {
                json::rename(&mut body, key, destination).map_err(InputBuildError::JsonRename)?;
            }
            let content_type = || (!mutates_content_type(replacements)).then(|| format.media_type().into());
            match json_example {
                Some(JsonExample::Edits { edits }) => {
                    let text = if body.is_null() { String::new() } else { String::from_utf8_lossy(&format.encode(&body)?).into_owned() };
                    (Some(crate::mutation::edit::apply(&text, edits).into_bytes()), content_type())
                }
                _ if body.is_null() || body.as_object().is_some_and(|object| object.is_empty()) => (None, None),
                _ => {
                    let encoded = format.encode(&body)?;
                    sent_body = Some(body);
                    (Some(encoded), content_type())
                }
            }
        }
    };

    let method = replacements
        .iter()
        .find(|(selector, _)| selector == crate::experiment::types::METHOD_SELECTOR)
        .and_then(|(_, value)| match value {
            ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text) => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_else(|| operation.method.as_str().to_string());
    Ok(ResolvedStepInput {
        url,
        method,
        headers,
        body: body_bytes,
        content_type,
        sent: crate::observation::SentRequest { body: sent_body, path },
    })
}

fn apply_replacements(mut body: Value, replacements: &[(String, ReplacementValue)]) -> Result<Value, InputBuildError> {
    for (selector, value) in replacements {
        if selector.starts_with("header.") || selector.starts_with("path.") || selector == crate::experiment::types::METHOD_SELECTOR {
            continue;
        }
        let path = selector.strip_prefix("body.").unwrap_or(selector);
        let mut missing = false;
        let written = match value {
            ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text) => {
                json::write_path(&mut body, path, &mut |_| Some(Value::String(text.clone())))
            }
            ReplacementValue::JsonValue(new) => json::write_path(&mut body, path, &mut |_| Some(new.clone())),
            ReplacementValue::Absent => json::write_path(&mut body, path, &mut |_| None),
            ReplacementValue::Edited(edits) => json::write_path(&mut body, path, &mut |current| {
                missing |= current.is_none();
                current.map(|current| Value::String(crate::mutation::edit::apply(&value_text(current), edits)))
            }),
        };
        if missing {
            return Err(nothing_to_edit(selector));
        }
        if written == 0 {
            return Err(InputBuildError::NowhereToWrite { selector: selector.to_owned() });
        }
    }
    Ok(body)
}

fn nothing_to_edit(selector: &str) -> InputBuildError {
    InputBuildError::NothingToEdit { selector: selector.to_owned() }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn bound_text(bindings: &[Binding], matches: impl Fn(&crate::experiment::selectors::InputSelector) -> bool) -> Option<String> {
    bindings
        .iter()
        .find(|binding| matches(&binding.selector))
        .map(|binding| binding_value_to_string(&binding.value))
}

const PATH_SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn build_url(
    operation: &ResolvedOperation,
    bindings: &[Binding],
    replacements: &[(String, ReplacementValue)],
    base_url: &Url,
) -> Result<(Url, Vec<(String, String)>), InputBuildError> {
    let mut path = operation.path_template.clone();
    let mut parameters = Vec::new();

    for (selector, value) in replacements {
        let Some(name) = selector.strip_prefix("path.") else {
            continue;
        };
        let text = match value {
            ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text) => text.clone(),
            ReplacementValue::JsonValue(Value::String(text)) => text.clone(),
            ReplacementValue::JsonValue(other) => other.to_string(),
            ReplacementValue::Absent => String::new(),
            ReplacementValue::Edited(edits) => {
                let current = bound_text(bindings, |selector| {
                    matches!(selector, crate::experiment::selectors::InputSelector::PathParam(bound) if bound == name)
                })
                .ok_or_else(|| nothing_to_edit(selector))?;
                crate::mutation::edit::apply(&current, edits)
            }
        };
        let encoded = percent_encoding::utf8_percent_encode(&text, PATH_SEGMENT).to_string();
        let placeholder = format!("{{{name}}}");
        if path.contains(&placeholder) {
            parameters.push((name.to_owned(), text));
        }
        path = path.replace(&placeholder, &encoded);
    }

    for binding in bindings {
        if let crate::experiment::selectors::InputSelector::PathParam(ref name) = binding.selector {
            let value_str = binding_value_to_string(&binding.value);
            let placeholder = format!("{{{}}}", name);
            if path.contains(&placeholder) {
                parameters.push((name.clone(), value_str.clone()));
            }
            path = path.replace(&placeholder, &value_str);
        }
    }

    let url = base_url
        .join(&path)
        .map_err(|e| InputBuildError::UrlError(e.to_string()))?;
    Ok((url, parameters))
}

fn binding_value_to_string(value: &BindingValue) -> String {
    match value {
        BindingValue::Literal(v) => match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
        BindingValue::Reference(r) => r.to_string(),
        BindingValue::Composite(parts) => parts
            .iter()
            .map(|p| match p {
                CompositePart::Literal(s) => s.clone(),
                CompositePart::Reference(r) => r.to_string(),
            })
            .collect(),
    }
}

fn build_headers(
    operation: &ResolvedOperation,
    bindings: &[Binding],
    replacements: &[(String, ReplacementValue)],
    format: PayloadFormat,
) -> Result<Vec<(String, String)>, InputBuildError> {
    let mut headers = Vec::new();

    for binding in bindings {
        if let crate::experiment::selectors::InputSelector::HeaderParam(ref name) = binding.selector
        {
            let value = binding_value_to_string(&binding.value);
            headers.push((name.clone(), value));
        }
    }

    for (selector, value) in replacements {
        if let Some(name) = selector.strip_prefix("header.") {
            let current = headers
                .iter()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone());
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            let val = match value {
                ReplacementValue::HeaderAscii(s) => s.clone(),
                ReplacementValue::JsonString(s) => s.clone(),
                ReplacementValue::JsonValue(Value::String(s)) => s.clone(),
                ReplacementValue::JsonValue(v) => v.to_string(),
                ReplacementValue::Absent => continue,
                ReplacementValue::Edited(edits) => {
                    crate::mutation::edit::apply(current.as_deref().ok_or_else(|| nothing_to_edit(selector))?, edits)
                }
            };
            headers.push((name.to_string(), val));
        }
    }

    if operation.request_body.is_some()
        && !mutates_content_type(replacements)
        && !headers
            .iter()
            .any(|(k, _)| k.to_lowercase() == "content-type")
    {
        headers.push(("Content-Type".into(), format.media_type().into()));
    }

    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::http::contract;
    use std::path::PathBuf;

    fn examples_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples")
    }

    #[test]
    fn mutated_headers_replace_bound_ones_and_absent_removes_them() {
        let contract = contract::load_contract(&examples_dir().join("create-record/openapi.yaml")).unwrap();
        let op = contract.operation_by_id("getTemplate").unwrap();
        let base_url = Url::parse("http://127.0.0.1:8080").unwrap();
        let bindings = vec![
            Binding {
                selector: crate::experiment::selectors::InputSelector::PathParam("id".into()),
                value: BindingValue::Literal(Value::from("t1")),
            },
            Binding {
                selector: crate::experiment::selectors::InputSelector::HeaderParam("X-Key".into()),
                value: BindingValue::Literal(Value::from("good-key")),
            },
        ];
        let sent = |replacements: &[(String, ReplacementValue)]| {
            build_step_request(op, &bindings, replacements, &base_url).unwrap()
        };
        let keys = |input: &ResolvedStepInput| -> Vec<String> {
            input.headers.iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("x-key"))
                .map(|(_, value)| value.clone())
                .collect()
        };
        assert_eq!(keys(&sent(&[])), vec!["good-key"]);
        let mutated = sent(&[("header.x-key".into(), ReplacementValue::HeaderAscii("bad é".into()))]);
        assert_eq!(keys(&mutated), vec!["bad é"]);
        let absent = sent(&[("header.X-Key".into(), ReplacementValue::Absent)]);
        assert!(keys(&absent).is_empty());
        assert_eq!(absent.url.path(), "/templates/t1");

        let flip = |at| crate::mutation::edit::TextEdit::Flip { at, with: 'Z', or: 'Y' };
        let edited = sent(&[
            ("header.X-Key".into(), ReplacementValue::Edited(vec![flip(0)])),
            ("path.id".into(), ReplacementValue::Edited(vec![flip(1)])),
        ]);
        assert_eq!(keys(&edited), vec!["Zood-key"]);
        assert_eq!(edited.url.path(), "/templates/tZ");
    }

    #[test]
    fn an_edit_without_a_value_to_edit_is_an_input_error() {
        let contract = contract::load_contract(&examples_dir().join("create-record/openapi.yaml")).unwrap();
        let base_url = Url::parse("http://127.0.0.1:8080").unwrap();
        let flip = || ReplacementValue::Edited(vec![crate::mutation::edit::TextEdit::Flip { at: 0, with: 'Z', or: 'Y' }]);
        let template = contract.operation_by_id("getTemplate").unwrap();
        let path_id = Binding {
            selector: crate::experiment::selectors::InputSelector::PathParam("id".into()),
            value: BindingValue::Literal(Value::from("t1")),
        };
        for (bindings, selector) in [(vec![path_id], "header.X-Key"), (Vec::new(), "path.id")] {
            let error = build_step_request(template, &bindings, &[(selector.into(), flip())], &base_url).unwrap_err();
            assert_eq!(error.to_string(), format!("'{selector}' has no value to edit (its bind to a previous step's output did not resolve)"));
        }
        let create = contract.operation_by_id("createRecord").unwrap();
        let error = build_step_request(create, &[], &[("body.missing".into(), flip())], &base_url).unwrap_err();
        assert!(matches!(error, InputBuildError::NothingToEdit { selector } if selector == "body.missing"));
    }

    #[test]
    fn mutated_path_values_are_encoded_as_one_segment() {
        let contract = contract::load_contract(&examples_dir().join("create-record/openapi.yaml")).unwrap();
        let op = contract.operation_by_id("getTemplate").unwrap();
        let base_url = Url::parse("http://127.0.0.1:8080").unwrap();
        let bindings = vec![Binding {
            selector: crate::experiment::selectors::InputSelector::PathParam("id".into()),
            value: BindingValue::Literal(Value::from("t1")),
        }];
        let path = |value: ReplacementValue| {
            build_step_request(op, &bindings, &[("path.id".into(), value)], &base_url).unwrap().url.path().to_owned()
        };
        assert_eq!(path(ReplacementValue::JsonString("../a b?x#é".into())), "/templates/..%2Fa%20b%3Fx%23%C3%A9");
        assert_eq!(path(ReplacementValue::Absent), "/templates/");
        assert_eq!(path(ReplacementValue::JsonString("ok-1._~".into())), "/templates/ok-1._~");

        let create = contract.operation_by_id("createRecord").unwrap();
        let plain = build_step_request(create, &[], &[], &base_url).unwrap();
        let with_path = build_step_request(
            create, &[], &[("path.title".into(), ReplacementValue::JsonString("x".into()))], &base_url,
        ).unwrap();
        assert_eq!(plain.body, with_path.body);
    }

    #[test]
    fn test_builds_create_record_request() {
        let contract_path = examples_dir().join("create-record/openapi.yaml");
        let contract = contract::load_contract(&contract_path).unwrap();
        let op = contract.operation_by_id("createRecord").unwrap();
        let base_url = Url::parse("http://127.0.0.1:8080").unwrap();

        let bindings: Vec<Binding> = vec![];
        let input = build_step_request(op, &bindings, &[], &base_url).unwrap();

        assert_eq!(input.method, "POST");
        assert!(input.url.path() == "/records", "url: {}", input.url);
        assert!(input.body.is_some());
        assert_eq!(input.content_type.as_deref(), Some("application/json"));
    }

    #[test]
    fn test_replacements_set_typed_values_and_remove_fields() {
        let contract_path = examples_dir().join("create-record/openapi.yaml");
        let contract = contract::load_contract(&contract_path).unwrap();
        let op = contract.operation_by_id("createRecord").unwrap();
        let base_url = Url::parse("http://127.0.0.1:8080").unwrap();
        let body = |replacements: &[(String, ReplacementValue)]| -> Value {
            let input = build_step_request(op, &[], replacements, &base_url).unwrap();
            serde_json::from_slice(&input.body.unwrap()).unwrap()
        };

        let removed = body(&[("body.title".into(), ReplacementValue::Absent)]);
        assert!(removed.get("title").is_none(), "{removed}");
        assert!(removed.get("reference").is_some(), "{removed}");

        let nested = body(&[("body.metadata.source".into(), ReplacementValue::Absent)]);
        assert_eq!(nested["metadata"], serde_json::json!({}), "{nested}");

        let typed = body(&[(
            "body.title".into(),
            ReplacementValue::JsonValue(serde_json::json!([1, 2])),
        )]);
        assert_eq!(typed["title"], serde_json::json!([1, 2]));

        let untouched = body(&[("body.nope.deeper".into(), ReplacementValue::Absent)]);
        assert_eq!(untouched, body(&[]));
    }

    #[test]
    fn header_replacements_leave_json_and_bodyless_requests_unchanged() {
        let contract = contract::load_contract(&examples_dir().join("create-record/openapi.yaml"))
            .unwrap();
        let base_url = Url::parse("http://127.0.0.1:8080").unwrap();
        let replacements = [("header.X-Test".into(), ReplacementValue::HeaderAscii("changed".into()))];
        for (operation_id, bindings) in [
            ("createRecord", vec![]),
            ("getRecordByReference", vec![Binding {
                selector: crate::experiment::selectors::InputSelector::PathParam("reference".into()),
                value: BindingValue::Literal(Value::String("test-reference".into())),
            }]),
        ] {
            let operation = contract.operation_by_id(operation_id).unwrap();
            let baseline = build_step_request(operation, &bindings, &[], &base_url).unwrap();
            let changed = build_step_request(operation, &bindings, &replacements, &base_url).unwrap();
            assert_eq!(changed.body, baseline.body);
            assert_eq!(changed.content_type, baseline.content_type);
            assert!(changed.headers.contains(&("X-Test".into(), "changed".into())));
        }
    }

    #[test]
    fn test_substitutes_path_params() {
        let contract_path = examples_dir().join("create-record/openapi.yaml");
        let contract = contract::load_contract(&contract_path).unwrap();
        let op = contract.operation_by_id("getRecordByReference").unwrap();
        let base_url = Url::parse("http://127.0.0.1:8080").unwrap();

        use crate::experiment::selectors::InputSelector;
        let bindings = vec![Binding {
            selector: InputSelector::PathParam("reference".into()),
            value: BindingValue::Literal(Value::String("my-ref-001".into())),
        }];

        let input = build_step_request(op, &bindings, &[], &base_url).unwrap();

        assert_eq!(input.method, "GET");
        assert!(
            input.url.path() == "/records/my-ref-001",
            "url: {}",
            input.url
        );
        assert!(input.body.is_none());
    }
}
