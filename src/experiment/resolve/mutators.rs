use super::*;
use crate::adapters::http::resolve::{field_schema, parameter_schema};

#[derive(Clone, Copy)]
pub(crate) enum ModeSite<'a> {
    Body(&'a ResolvedOperation),
    Http(&'a ResolvedOperation),
    File,
    Envar,
}

impl ModeSite<'_> {
    fn owner(self) -> ModeOwner {
        match self {
            Self::Body(_) | Self::File => ModeOwner::Json,
            Self::Http(_) => ModeOwner::Http,
            Self::Envar => ModeOwner::Envar,
        }
    }
}

pub(crate) fn value_mode(raw: &crate::config::RawMutator, site: ModeSite, default: &str) -> Result<ValueMode, String> {
    let owner = site.owner();
    let name = match raw.mode.as_deref() {
        Some(name) if owner.accepts(name) => name,
        Some(name) => {
            return Err(format!("unknown {} mode '{name}' (expected one of: {})", owner.name(), owner.modes().join(", ")));
        }
        None => default,
    };
    Ok(match name {
        "file" => ValueMode::Lines,
        "edge_cases" | "schema_valid" => ValueMode::EdgeCases,
        "unconstrained" => ValueMode::Unconstrained,
        "schema" => ValueMode::Schema,
        "values" => ValueMode::Values,
        "absent" => ValueMode::Absent,
        "methods" => ValueMode::Methods,
        generator => ValueMode::Text(text_mode(raw, site, generator)?),
    })
}

pub(crate) fn text_mode(
    raw: &crate::config::RawMutator,
    site: ModeSite,
    name: &str,
) -> Result<crate::mutation::text::TextGenerator, String> {
    use crate::mutation::text::{Alphabet, TextGenerator, TextLength, Transport, MAX_TEXT_CHARS};
    let unknown = || format!("unknown {} mode '{name}'", site.owner().name());
    if let ModeSite::Envar = site {
        let alphabet = Alphabet::parse(name, Transport::Env).ok_or_else(unknown)?;
        if let Some(count) = raw.flips {
            return Ok(TextGenerator { alphabet, length: TextLength::Flips(flip_count(count)) });
        }
        let Some(length) = raw.length.as_ref() else {
            return Ok(TextGenerator { alphabet, length: TextLength::Short });
        };
        let reference = length.reference.ok_or("envar length requires 'reference'")?;
        let max = length.max.unwrap_or(256);
        if reference == 0 || reference >= max || max > MAX_TEXT_CHARS {
            return Err(format!("envar length requires 0 < reference < max <= {MAX_TEXT_CHARS}"));
        }
        return Ok(TextGenerator::bounded(alphabet, reference, reference, max));
    }
    if let Some(count) = raw.flips {
        let transport = match site {
            ModeSite::Http(_)
                if raw.fields.iter().flatten().any(|field| HttpField::parse(field).is_some_and(|field| field.is_header())) =>
            {
                Transport::Header
            }
            _ => Transport::Text,
        };
        let alphabet = Alphabet::parse(name, transport).ok_or_else(unknown)?;
        return Ok(TextGenerator { alphabet, length: TextLength::Flips(flip_count(count)) });
    }
    if raw.length.is_none() && Alphabet::parse(name, Transport::Text) == Some(Alphabet::Alphanum) {
        return Ok(TextGenerator { alphabet: Alphabet::Alphanum, length: TextLength::NearBaseline });
    }
    match site {
        ModeSite::Body(operation) | ModeSite::Http(operation) => resolve_text_generator(raw, operation),
        ModeSite::File | ModeSite::Envar => {
            text_generator(raw, Alphabet::parse(name, Transport::Text).ok_or_else(unknown)?, None)
        }
    }
}

pub(crate) fn text_field(raw: &crate::config::RawMutator) -> Result<&str, String> {
    match raw.fields.as_deref() {
        Some([field]) if field.split('.').all(|segment| !segment.is_empty()) => Ok(field),
        _ => Err("text length policies and corpus mutators require exactly one field".into()),
    }
}

pub(crate) fn resolve_text_generator(
    raw: &crate::config::RawMutator,
    operation: &ResolvedOperation,
) -> Result<crate::mutation::text::TextGenerator, String> {
    use crate::mutation::text::{Alphabet, Transport};
    let field = text_field(raw)?;
    let http_field = (raw.r#use == "http").then(|| HttpField::parse(field)).flatten();
    let schema = match &http_field {
        Some(http_field) => parameter_schema(operation, http_field),
        None => operation.request_body.as_ref().and_then(|body| field_schema(&body.schema.0, field)),
    };
    let transport = if http_field.as_ref().is_some_and(HttpField::is_header) { Transport::Header } else { Transport::Text };
    let alphabet = Alphabet::parse(raw.mode.as_deref().unwrap_or("alphanum"), transport)
        .ok_or_else(|| format!("text corpus mode must be {}", crate::config::modes::generator_list()))?;
    text_generator(raw, alphabet, schema)
}

pub(crate) fn text_generator(
    raw: &crate::config::RawMutator,
    alphabet: crate::mutation::text::Alphabet,
    schema: Option<FieldSchema>,
) -> Result<crate::mutation::text::TextGenerator, String> {
    use crate::mutation::text::{TextGenerator, MAX_TEXT_CHARS};
    let field = text_field(raw)?;
    let max = raw.length.as_ref().and_then(|length| length.max).unwrap_or(256);
    let (below, above) = if let Some(reference) = raw.length.as_ref().and_then(|length| length.reference) {
        (reference, reference)
    } else {
        let bound = |key| {
            schema.as_ref()?.schema.get(key)?.as_u64().and_then(|value| usize::try_from(value).ok())
        };
        bound("minLength").zip(bound("maxLength"))
            .ok_or_else(|| format!(
                "field '{field}' with mode: {} needs length: {{reference: N}} \
                 (its schema does not declare both minLength and maxLength)",
                raw.mode.as_deref().unwrap_or("alphanum")
            ))?
    };
    if below == 0 || below > above || above >= max || max > MAX_TEXT_CHARS {
        return Err(format!("field '{field}' requires 0 < lower bound <= upper bound < length.max <= {MAX_TEXT_CHARS}"));
    }
    Ok(TextGenerator::bounded(alphabet, below, above, max))
}

pub(crate) fn check_one_expect_per_field<'a>(mutators: impl IntoIterator<Item = &'a MutatorDecl>) -> Result<(), String> {
    let mut expected: HashMap<String, &crate::experiment::types::MutatorExpect> = HashMap::new();
    for mutator in mutators {
        let Some(expect) = mutator.expect() else { continue };
        let selectors: Vec<(String, String)> = match mutator {
            MutatorDecl::Json { fields, file, .. } => fields
                .iter()
                .flatten()
                .map(|field| match file {
                    Some(file) => (crate::experiment::types::file_selector(&file.file, field), format!("field '{field}' of {}", file.file)),
                    None => (format!("body.{field}"), format!("field '{field}'")),
                })
                .collect(),
            MutatorDecl::Http { fields, .. } => fields
                .iter()
                .map(|field| (field.selector().to_ascii_lowercase(), format!("http field '{}'", field.selector())))
                .collect(),
            MutatorDecl::Body { file, .. } => vec![(
                "body".into(),
                file.as_ref().map_or_else(|| "the body".to_owned(), |file| format!("the body of {}", file.file)),
            )],
            _ => Vec::new(),
        };
        for (selector, label) in selectors {
            if expected.insert(selector, expect).is_some_and(|earlier| earlier != expect) {
                return Err(format!("{label} has a different 'expect' in more than one mutator"));
            }
        }
    }
    Ok(())
}

pub(crate) fn resolve_mutator_expect(
    raw_step: &RawStep,
    raw: &crate::config::RawMutator,
) -> Result<Option<crate::experiment::types::MutatorExpect>, String> {
    use crate::config::RawMutatorExpect;
    use crate::experiment::types::MutatorExpect;
    let Some(expect) = &raw.expect else {
        return Ok(None);
    };
    let assert = match expect {
        RawMutatorExpect::Keyword(word) if word == "refuses" => return Ok(Some(MutatorExpect::Refuses)),
        RawMutatorExpect::Keyword(other) => {
            return Err(format!("expect: '{other}' is unknown (use refuses, or select with equals, one_of, not_equals, matches, length_equals, contains, exists or absent)"));
        }
        RawMutatorExpect::Assert(assert) => assert,
    };
    let local = |field: &str, source: &str| -> Result<ObservationSelector, String> {
        let (step, selector) = selectors::parse_full_observation_selector(source)
            .map_err(|error| format!("expect {field}: {error}"))?;
        if step.is_some() {
            return Err(format!("expect {field}: '{source}' must select this step's own observation"));
        }
        check_observation_protocol(raw_step, &selector, source).map_err(|error| format!("expect {field}: {error}"))?;
        Ok(selector)
    };
    let kind = match assert.kind.as_deref() {
        None => None,
        Some("security") => Some(crate::experiment::types::OracleKind::Security),
        Some("check") => Some(crate::experiment::types::OracleKind::Check),
        Some(other) => return Err(format!("expect kind '{other}' is unknown (expected 'security' or 'check')")),
    };
    let condition = resolve_expect(&crate::config::RawExpectBlock {
        equals: assert.equals.clone(),
        one_of: assert.one_of.clone(),
        not_equals: assert.not_equals.clone(),
        matches: assert.matches.clone(),
        length_equals: assert.length_equals.clone(),
        contains: assert.contains.clone(),
        each: assert.each.clone(),
        count: assert.count.clone(),
        exists: assert.exists,
        absent: assert.absent,
    })
    .map_err(|error| format!("expect {error}"))?;
    if let Some(output) = condition.expected().iter().find(|expected| matches!(expected, Expected::Output { .. })) {
        return Err(format!("expect: {output} takes a value from another step, which only an oracle's expect supports"));
    }
    let when_condition = assert
        .r#when
        .as_ref()
        .map(|when| Ok::<_, String>(crate::experiment::types::WhenCondition {
            select: local("when.select", &when.select)?,
            equals: when.equals.clone(),
        }))
        .transpose()?;
    Ok(Some(MutatorExpect::Assert(Box::new(OracleDecl {
        id: definition_named(&raw_step.protocol).map_or(crate::evaluation::case::HTTP_EXPECT_RULE, |definition| definition.expect_rule).into(),
        oracle_type: OracleType::Assert,
        kind,
        setup: false,
        select: Some(local("select", &assert.select)?),
        when_condition,
        expect: Some(condition),
        record_reference: None,
    }))))
}

pub(crate) fn body_plan(raw: &crate::config::RawMutator) -> Option<crate::mutation::body::EditPlan> {
    match (raw.flips, raw.edits, &raw.byte_sizes) {
        (Some(flips), _, _) => Some(crate::mutation::body::EditPlan::Flips(flip_count(flips))),
        (None, None, Some(_)) => None,
        (None, edits, _) => Some(crate::mutation::body::EditPlan::Mixed { max: edits.map_or(4, |edits| edits.max) }),
    }
}

pub(crate) fn byte_sizes(raw: &crate::config::RawMutator) -> Vec<usize> {
    raw.byte_sizes.iter().flatten().map(|&bytes| bytes as usize).collect()
}

pub(crate) fn flip_count(flips: crate::config::RawFlips) -> crate::mutation::text::FlipCount {
    let (min, max, each) = flips.bounds();
    crate::mutation::text::FlipCount { min: usize::from(min), max: usize::from(max), each: each.map(usize::from) }
}

pub(crate) fn body_alphabet(raw: &crate::config::RawMutator) -> Result<crate::mutation::text::Alphabet, String> {
    let name = raw.mode.as_deref().unwrap_or("raw");
    crate::mutation::text::Alphabet::parse(name, crate::mutation::text::Transport::Text)
        .filter(|_| ModeOwner::Body.accepts(name))
        .ok_or_else(|| format!("use: body takes mode: {} (found {name})", crate::config::modes::generator_list()))
}
