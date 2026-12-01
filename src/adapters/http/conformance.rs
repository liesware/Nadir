use super::schema_validator::{ResponseCheck, SchemaValidatorCache};
use crate::evaluation::{OracleEvaluation, Verdict, ViolationCategory};
use crate::observation::StepObservation;

pub(crate) fn openapi(observation: Option<&StepObservation>, declared: &[u16]) -> Verdict {
    let Some(response) = observation.and_then(StepObservation::as_http).filter(|response| !response.truncated) else {
        return Verdict::Inconclusive;
    };
    if (500..600).contains(&response.status) {
        return Verdict::Fail {
            category: ViolationCategory::ServerError,
        };
    }
    let documented = declared.is_empty()
        || declared.contains(&0)
        || declared.contains(&response.status);
    let json = response
        .headers
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case("content-type") && value.contains("json"));
    if !(200..600).contains(&response.status)
        || !documented
        || (json
            && !response.body.is_empty()
            && crate::formats::json::decode(&response.body).is_err())
    {
        Verdict::Fail {
            category: ViolationCategory::Conformance,
        }
    } else {
        Verdict::Pass
    }
}

pub(crate) fn openapi_schema(
    observation: Option<&StepObservation>,
    operation_id: &str,
    schema_cache: &SchemaValidatorCache,
) -> OracleEvaluation {
    let make = |verdict, reason, schema_location| OracleEvaluation {
        verdict,
        observed: None,
        reason,
        schema_location, element: None,
    };
    let fail = |reason, location| {
        make(
            Verdict::Fail {
                category: ViolationCategory::Conformance,
            },
            Some(reason),
            location,
        )
    };
    let Some(response) = observation.and_then(StepObservation::as_http).filter(|response| !response.truncated) else {
        return make(
            Verdict::Inconclusive,
            Some("response unavailable or truncated"),
            None,
        );
    };
    let response_location = || Some(format!("response {}", response.status));
    let Some(check) = schema_cache
        .get(operation_id)
        .and_then(|responses| responses.get(&response.status))
    else {
        return fail(
            "status is not declared in the OpenAPI contract",
            response_location(),
        );
    };
    match check {
        ResponseCheck::Bodyless if response.body.is_empty() => make(Verdict::Pass, None, None),
        ResponseCheck::Bodyless => fail("response must have no body", response_location()),
        ResponseCheck::Json(_) if response.body.is_empty() => {
            fail("response requires a JSON body", response_location())
        }
        ResponseCheck::Json(validator) => match crate::formats::json::decode(&response.body) {
            Err(_) => fail("response body is not valid JSON", response_location()),
            Ok(instance) => match validator.validate(&instance) {
                Ok(()) => make(Verdict::Pass, None, None),
                Err(error) => fail(
                    "response does not match the declared schema",
                    Some(format!(
                        "response {} schema {}",
                        response.status,
                        error.location()
                    )),
                ),
            },
        },
    }
}
