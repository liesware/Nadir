use crate::adapters::http::transport::HttpObservation;
use crate::formats::json;

#[derive(Debug, Clone)]
pub enum StepObservation {
    Http(HttpObservation),
    Cli(crate::adapters::cli::CliObservation),
    #[cfg(test)]
    InMemory(serde_json::Value),
}

impl StepObservation {
    pub fn as_http(&self) -> Option<&HttpObservation> {
        match self {
            Self::Http(response) => Some(response),
            Self::Cli(_) => None,
            #[cfg(test)]
            Self::InMemory(_) => None,
        }
    }

    pub fn http_status(&self) -> Option<u16> {
        self.as_http().map(|response| response.status)
    }

    pub(crate) fn as_cli(&self) -> Option<&crate::adapters::cli::CliObservation> {
        match self {
            Self::Cli(observation) => Some(observation),
            _ => None,
        }
    }

    pub(crate) fn is_truncated(&self) -> bool {
        self.as_http().is_some_and(|response| response.truncated)
    }

    pub(crate) fn select(&self, selector: &ObservationSelector) -> SelectedValue {
        match self {
            Self::Http(response) => select_response(selector, response),
            Self::Cli(cli) => match selector {
                ObservationSelector::ProcessExitCode => {
                    SelectedValue::Present(serde_json::Value::from(cli.exit_code))
                }
                ObservationSelector::ProcessStdout => {
                    SelectedValue::Present(serde_json::Value::String(cli.stdout.clone()))
                }
                ObservationSelector::ProcessStdoutJson(path) => match json::decode(cli.stdout.trim().as_bytes()) {
                    Ok(root) => select_json_path(&root, path),
                    Err(_) => SelectedValue::Missing,
                },
                ObservationSelector::ProcessStderr => {
                    SelectedValue::Present(serde_json::Value::String(cli.stderr.clone()))
                }
                ObservationSelector::ProcessTimedOut => {
                    SelectedValue::Present(serde_json::Value::Bool(cli.timed_out))
                }
                ObservationSelector::ProcessReady => match cli.ready {
                    Some(ready) => SelectedValue::Present(serde_json::Value::Bool(ready)),
                    None => SelectedValue::Missing,
                },
                ObservationSelector::ProcessStoppedCode => match cli.stopped_code {
                    Some(code) => SelectedValue::Present(serde_json::Value::from(code)),
                    None => SelectedValue::Missing,
                },
                _ => SelectedValue::Unavailable(ObservationError::NoResponse),
            },
            #[cfg(test)]
            Self::InMemory(value) => match selector {
                ObservationSelector::Body(path) => select_json_path(value, path),
                _ => SelectedValue::Unavailable(ObservationError::NoResponse),
            },
        }
    }
}
use crate::experiment::selectors::{JsonPathSegment, ObservationSelector, RequestSelector};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SentRequest {
    pub body: Option<Value>,
    pub path: Vec<(String, String)>,
}

impl SentRequest {
    pub(crate) fn select(&self, selector: &RequestSelector) -> SelectedValue {
        match selector {
            RequestSelector::Body(path) => self
                .body
                .as_ref()
                .map_or(SelectedValue::Missing, |root| select_json_path(root, path)),
            RequestSelector::Path(name) => self
                .path
                .iter()
                .find(|(parameter, _)| parameter == name)
                .map_or(SelectedValue::Missing, |(_, value)| SelectedValue::Present(Value::String(value.clone()))),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SelectedValue {
    Unavailable(ObservationError),
    Missing,
    Present(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservationError {
    NoResponse,
    ResponseLimit,
    InvalidJson,
}

impl ObservationError {
    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::NoResponse => "response unavailable",
            Self::ResponseLimit => "response limit exceeded",
            Self::InvalidJson => "response body is not valid JSON",
        }
    }
}

pub(crate) fn select_response(
    selector: &ObservationSelector,
    response: &HttpObservation,
) -> SelectedValue {
    if response.truncated {
        return SelectedValue::Unavailable(ObservationError::ResponseLimit);
    }
    let value = match selector {
        ObservationSelector::Status => Some(Value::from(response.status)),
        ObservationSelector::Header(name) => response
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| Value::String(value.clone())),
        ObservationSelector::Text => Some(Value::String(String::from_utf8_lossy(&response.body).into_owned())),
        ObservationSelector::Body(_) if response.body.is_empty() => None,
        ObservationSelector::Body(path) => {
            let Ok(root) = json::decode(&response.body) else {
                return SelectedValue::Unavailable(ObservationError::InvalidJson);
            };
            return select_json_path(&root, path);
        }
        ObservationSelector::Step { .. }
        | ObservationSelector::Copies(_)
        | ObservationSelector::ProcessExitCode
        | ObservationSelector::ProcessStdout
        | ObservationSelector::ProcessStdoutJson(_)
        | ObservationSelector::ProcessStderr
        | ObservationSelector::ProcessTimedOut
        | ObservationSelector::ProcessReady
        | ObservationSelector::ProcessStoppedCode => {
            return SelectedValue::Unavailable(ObservationError::NoResponse)
        }
    };
    value.map_or(SelectedValue::Missing, SelectedValue::Present)
}

fn select_json_path(root: &Value, path: &[JsonPathSegment]) -> SelectedValue {
    json::select(root, path).map_or(SelectedValue::Missing, SelectedValue::Present)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_text_is_the_whole_body_whatever_its_format() {
        let text = |body: &[u8]| select_response(&ObservationSelector::Text, &make_obs(body, 200));
        assert_eq!(text(br#"{"a":1}"#), SelectedValue::Present(Value::String(r#"{"a":1}"#.into())));
        assert_eq!(text(b"nadir_requests_total 3\n"), SelectedValue::Present(Value::String("nadir_requests_total 3\n".into())));
        assert_eq!(text(b""), SelectedValue::Present(Value::String(String::new())));
        assert_eq!(text(&[0xff, b'a']), SelectedValue::Present(Value::String("\u{fffd}a".into())));
    }

    #[test]
    fn a_sent_request_selects_its_body_and_path_values() {
        let sent = SentRequest {
            body: Some(serde_json::json!({"plaintext": "hola", "items": [{"n": 1}]})),
            path: vec![("kid".into(), "k 1".into())],
        };
        let body = |path: Vec<JsonPathSegment>| sent.select(&RequestSelector::Body(path));
        assert_eq!(body(vec!["plaintext".into()]), SelectedValue::Present(Value::String("hola".into())));
        assert_eq!(body(vec!["items".into(), JsonPathSegment::Index(0), "n".into()]), SelectedValue::Present(Value::from(1)));
        assert_eq!(body(vec!["missing".into()]), SelectedValue::Missing);
        assert_eq!(sent.select(&RequestSelector::Path("kid".into())), SelectedValue::Present(Value::String("k 1".into())));
        assert_eq!(sent.select(&RequestSelector::Path("other".into())), SelectedValue::Missing);
        assert_eq!(SentRequest::default().select(&RequestSelector::Body(vec!["plaintext".into()])), SelectedValue::Missing);
    }

    fn make_obs(body: &[u8], status: u16) -> HttpObservation {
        HttpObservation {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.to_vec(),
            truncated: false,
        }
    }

    #[test]
    fn test_select_array_element() {
        let obs = make_obs(
            br#"{"items": [{"id": "a"}, {"id": "b"}]}"#,
            200,
        );
        let selector = ObservationSelector::Body(vec![
            JsonPathSegment::Key("items".into()),
            JsonPathSegment::Index(0),
            JsonPathSegment::Key("id".into()),
        ]);
        let result = select_response(&selector, &obs);
        assert_eq!(result, SelectedValue::Present(serde_json::json!("a")));
    }

    #[test]
    fn test_select_array_second_element() {
        let obs = make_obs(
            br#"{"items": [{"id": "a"}, {"id": "b"}]}"#,
            200,
        );
        let selector = ObservationSelector::Body(vec![
            JsonPathSegment::Key("items".into()),
            JsonPathSegment::Index(1),
            JsonPathSegment::Key("id".into()),
        ]);
        let result = select_response(&selector, &obs);
        assert_eq!(result, SelectedValue::Present(serde_json::json!("b")));
    }

    #[test]
    fn test_select_array_out_of_range() {
        let obs = make_obs(
            br#"{"items": [{"id": "a"}]}"#,
            200,
        );
        let selector = ObservationSelector::Body(vec![
            JsonPathSegment::Key("items".into()),
            JsonPathSegment::Index(99),
            JsonPathSegment::Key("id".into()),
        ]);
        let result = select_response(&selector, &obs);
        assert_eq!(result, SelectedValue::Missing);
    }

    #[test]
    fn test_select_array_index_on_non_array() {
        let obs = make_obs(br#"{"items": {"id": "a"}}"#, 200);
        let selector = ObservationSelector::Body(vec![
            JsonPathSegment::Key("items".into()),
            JsonPathSegment::Index(0),
            JsonPathSegment::Key("id".into()),
        ]);
        let result = select_response(&selector, &obs);
        assert_eq!(result, SelectedValue::Missing);
    }

    #[test]
    fn test_select_missing_key() {
        let obs = make_obs(br#"{"items": []}"#, 200);
        let selector = ObservationSelector::Body(vec![
            JsonPathSegment::Key("nonexistent".into()),
        ]);
        let result = select_response(&selector, &obs);
        assert_eq!(result, SelectedValue::Missing);
    }

    #[test]
    fn test_select_explicit_null() {
        let obs = make_obs(br#"{"value": null}"#, 200);
        let selector = ObservationSelector::Body(vec![
            JsonPathSegment::Key("value".into()),
        ]);
        let result = select_response(&selector, &obs);
        assert_eq!(result, SelectedValue::Present(serde_json::Value::Null));
    }

    #[test]
    fn test_select_object_value_is_present() {
        let obs = make_obs(br#"{"items": [{"id": 42}]}"#, 200);
        let selector = ObservationSelector::Body(vec![
            JsonPathSegment::Key("items".into()),
            JsonPathSegment::Index(0),
            JsonPathSegment::Key("id".into()),
        ]);
        let result = select_response(&selector, &obs);
        assert_eq!(result, SelectedValue::Present(serde_json::json!(42)));
    }

    #[test]
    fn test_cli_process_exit_code_selection() {
        let cli = crate::adapters::cli::CliObservation {
            exit_code: 0,
            stdout: "ok".into(),
            stderr: String::new(),
            timed_out: false,
            ready: None,
            stopped_code: None,
            process_diagnostic: None,
        };
        let obs = StepObservation::Cli(cli);
        assert_eq!(
            obs.select(&ObservationSelector::ProcessExitCode),
            SelectedValue::Present(serde_json::Value::from(0))
        );
        assert_eq!(
            obs.select(&ObservationSelector::ProcessTimedOut),
            SelectedValue::Present(serde_json::Value::Bool(false))
        );
    }
}
