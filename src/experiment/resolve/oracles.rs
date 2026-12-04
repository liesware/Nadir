use super::*;

pub(crate) const EXPECT_OPTIONS: &str =
    "requires exactly one of equals, non-empty one_of, not_equals, matches, length_equals, contains, not_contains, each, count, exists: true, or absent: true";

pub(crate) fn resolve_expect(expect: &RawExpectBlock) -> Result<ExpectCondition, String> {
    let flag = |value: Option<bool>, condition: ExpectCondition| {
        value.map(|set| if set { Ok(condition) } else { Err(EXPECT_OPTIONS.to_owned()) })
    };
    let conditions = [
        expect.equals.as_ref().map(|value| expected_value(value).map(ExpectCondition::Equals)),
        expect.one_of.as_ref().map(|values| match values.is_empty() {
            true => Err(EXPECT_OPTIONS.to_owned()),
            false => values.iter().map(expected_value).collect::<Result<_, _>>().map(ExpectCondition::OneOf),
        }),
        expect.not_equals.as_ref().map(|value| expected_value(value).map(ExpectCondition::NotEquals)),
        expect.matches.as_deref().map(|source| Pattern::new(source).map(ExpectCondition::Matches)),
        expect.length_equals.as_ref().map(|value| expected_length(value).map(ExpectCondition::LengthEquals)),
        expect.contains.as_ref().map(|value| expected_value(value).map(ExpectCondition::Contains)),
        expect.not_contains.as_ref().map(|value| expected_value(value).map(ExpectCondition::NotContains)),
        expect.each.as_deref().map(|inner| match resolve_expect(inner)? {
            ExpectCondition::Each { .. } => Err("each cannot contain another each".to_owned()),
            condition => Ok(ExpectCondition::Each { condition: Box::new(condition), paired: Vec::new() }),
        }),
        expect.count.as_deref().map(resolve_count),
        flag(expect.exists, ExpectCondition::Exists),
        flag(expect.absent, ExpectCondition::Absent),
    ];
    let mut present = conditions.into_iter().flatten();
    match (present.next(), present.next()) {
        (Some(condition), None) => condition,
        _ => Err(EXPECT_OPTIONS.into()),
    }
}

pub(crate) fn resolve_count(count: &crate::config::RawCountBlock) -> Result<ExpectCondition, String> {
    let condition = match resolve_expect(&count.matching)? {
        ExpectCondition::Each { .. } | ExpectCondition::Count { .. } => {
            return Err("count.matching takes a single condition, not each or count".into());
        }
        condition => condition,
    };
    let comparison = match (count.equals, count.at_most, count.at_least) {
        (Some(number), None, None) => CountComparison::Equals(number),
        (None, Some(number), None) => CountComparison::AtMost(number),
        (None, None, Some(number)) => CountComparison::AtLeast(number),
        _ => return Err("count takes matching and exactly one of equals, at_most or at_least".into()),
    };
    Ok(ExpectCondition::Count { condition: Box::new(condition), comparison })
}

pub(crate) fn expected_length(value: &Value) -> Result<Expected, String> {
    match expected_value(value)? {
        Expected::Literal(Value::Number(number)) if number.as_u64().is_some() => Ok(Expected::Literal(Value::Number(number))),
        Expected::Output { step_id, output_name } => Ok(Expected::Output { step_id, output_name }),
        _ => Err(format!("length_equals takes a whole number of 0 or more, or ${{steps.<id>.outputs.<name>}} (found {value})")),
    }
}

pub(crate) fn expected_value(value: &Value) -> Result<Expected, String> {
    let Some(text) = value.as_str() else {
        return Ok(Expected::Literal(value.clone()));
    };
    match selectors::parse_reference(text) {
        Some(Ok(Reference::CaseId)) => Ok(Expected::CaseId),
        Some(Ok(Reference::StepOutput { step_id, output_name })) => Ok(Expected::Output { step_id, output_name }),
        Some(Ok(_)) => Err(format!(
            "'{text}' cannot be an expected value; use a literal, ${{case.id}} or ${{steps.<id>.outputs.<name>}}"
        )),
        _ if text.contains("${steps.") => Err(format!(
            "'{text}' is not one whole ${{steps.<id>.outputs.<name>}} reference"
        )),
        _ => Ok(Expected::Literal(value.clone())),
    }
}

pub(crate) fn resolve_oracles(
    raw_step: &RawStep,
    references: &StepReferences<'_>,
    position: usize,
) -> Result<Vec<OracleDecl>, ResolutionError> {
    let mut oracles = Vec::new();

    for raw_oracle in &raw_step.oracles {
        let oracle_type = match raw_oracle.r#use.as_str() {
            "openapi" => OracleType::OpenApi,
            "openapi_schema" => OracleType::OpenApiSchema,
            "assert" => OracleType::Assert,
            "record_absent" => OracleType::RecordAbsent,
            other => {
                return Err(ResolutionError::UnsupportedConstruct {
                    step_id: raw_step.id.clone(),
                    detail: format!("unknown oracle type: '{}'", other),
                });
            }
        };

        let id = match (&raw_oracle.id, &oracle_type) {
            (Some(id), _) => id.clone(),
            (None, OracleType::OpenApi) => "openapi".into(),
            (None, _) => {
                return Err(ResolutionError::UnsupportedConstruct {
                    step_id: raw_step.id.clone(),
                    detail: format!("oracle 'use: {}' needs an 'id'", raw_oracle.r#use),
                });
            }
        };

        let kind = match raw_oracle.kind.as_deref() {
            None => None,
            Some("security") => Some(OracleKind::Security),
            Some("check") => Some(OracleKind::Check),
            Some(other) => {
                return Err(ResolutionError::UnsupportedConstruct {
                    step_id: raw_step.id.clone(),
                    detail: format!("unknown oracle kind '{other}' (expected 'security' or 'check')"),
                });
            }
        };

        let invalid_field = |field: &str, error: String| ResolutionError::UnsupportedConstruct {
            step_id: raw_step.id.clone(),
            detail: format!("oracle '{id}' {field}: {error}"),
        };
        if matches!(&oracle_type, OracleType::Assert) {
            if raw_oracle.select.is_none() {
                return Err(invalid_field("select", "required for use: assert".into()));
            }
            if raw_oracle.expect.is_none() {
                return Err(invalid_field("expect", "required for use: assert".into()));
            }
        } else if definition_named(&raw_step.protocol)
            .is_some_and(|definition| definition.observes == Observes::Process)
        {
            return Err(invalid_field(
                "use",
                format!("'{}' requires an HTTP response", raw_oracle.r#use),
            ));
        }

        let parse_selector = |field: &str, source: &str| -> Result<ObservationSelector, ResolutionError> {
            let (step_id, selector) = selectors::parse_full_observation_selector(source)
                .map_err(|error| invalid_field(field, error))?;
            if let Some(step_id) = step_id {
                let (relation, observed_step) = references.check(position, &step_id, true)
                    .map_err(|error| reference_error(error, &raw_step.id, &step_id))?;
                check_observation_protocol(observed_step, &selector, source)
                    .map_err(|error| invalid_field(field, error))?;
                if relation == Ordering::Less {
                    return Ok(ObservationSelector::Step { step_id, selector: Box::new(selector) });
                }
            } else {
                check_observation_protocol(raw_step, &selector, source)
                    .map_err(|error| invalid_field(field, error))?;
            }
            Ok(selector)
        };

        let select = raw_oracle.select.as_deref()
            .map(|source| parse_selector("select", source))
            .transpose()?;
        let when_condition = raw_oracle.r#when.as_ref().map(|when| {
            Ok::<_, ResolutionError>(WhenCondition {
                select: parse_selector("when.select", &when.select)?,
                equals: when.equals.clone(),
            })
        }).transpose()?;
        let expect = raw_oracle.expect.as_ref().map(resolve_expect).transpose()
            .map_err(|error| invalid_field("expect", error))?;
        let mut expect = expect;
        for (step_id, output_name) in expect.iter().flat_map(ExpectCondition::outputs) {
            validate_output(&raw_step.id, step_id, output_name, references, position, true)?;
        }
        if let Some(condition) = expect.as_mut() {
            pair_each(condition, references);
        }
        let record_reference = raw_oracle.record_reference.as_deref()
            .map(|source| local_observation_selector(raw_step, source)
                .map_err(|error| invalid_field("record_reference", error)))
            .transpose()?;

        oracles.push(OracleDecl {
            id,
            oracle_type,
            kind,
            setup: raw_oracle.setup.unwrap_or(false),
            select,
            when_condition,
            expect,
            record_reference,
        });
    }

    Ok(oracles)
}

pub(crate) fn pair_each(expect: &mut ExpectCondition, references: &StepReferences<'_>) {
    if let ExpectCondition::Each { condition, paired } = expect {
        *paired = condition
            .outputs()
            .filter(|(step_id, output_name)| references.projects_list(step_id, output_name))
            .map(|(step_id, output_name)| (step_id.to_owned(), output_name.to_owned()))
            .collect();
    }
}
