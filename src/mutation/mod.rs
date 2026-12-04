pub mod body;
pub mod edit;
pub mod fuzz;
pub mod text;

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapters::http::{contract::ResolvedContract, execution::baseline_value};
use crate::experiment::types::{
    Experiment, FieldSchema, HttpField, ValueMode, MutatorDecl, ReplacementValue, Step,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PartDescriptor {
    pub step_id: String,
    pub canonical_selector: String,
    pub input_kind: InputKind,
    pub representation: ValueRepresentation,
    pub mutation_mode: Option<ValueMode>,
    pub mutator_index: Option<usize>,
}

impl PartDescriptor {
    fn uses_mutator(&self, index: usize) -> bool {
        self.mutator_index.is_none_or(|own| own == index)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputKind {
    JsonField,
    HeaderField,
    PathField,
    EnvVar,
    Method,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueRepresentation {
    JsonString,
    HeaderAscii,
}

#[derive(Debug, Clone)]
pub struct CasePlan {
    pub descriptors: Vec<PartDescriptor>,
    pub replacements: Vec<Option<ReplacementValue>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionVariant {
    pub step_id: String,
    pub selector: String,
    #[serde(flatten)]
    identity: VariantIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutator: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum VariantIdentity {
    Stable { variant_id: VariantId },
    Legacy { choice: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "option")]
enum VariantId {
    Empty,
    LongLowercase,
    LongUppercase,
    Unicode,
    Reserved,
    NulByte,
    HugeUppercase,
    ScriptTag,
    SqlQuote,
    TemplateSyntax,
    NullString,
    MissingField,
    NullValue,
    WrongTypeString,
    WrongTypeNumber,
    WrongTypeBoolean,
    WrongTypeArray,
    WrongTypeObject,
    TooShort,
    AtMaxLength,
    OverMaxLength,
    BadFormat,
    NotInEnum,
    BelowMinimum,
    AboveMaximum,
    Fraction,
    IntegerOverflow,
    HugeNumber,
    NegativeOne,
    EmptyArray,
    OverMaxItems,
    EmptyObject,
    Custom(usize),
    Header(usize),
    Absent,
    Line { line: usize, file: u64 },
    Flips { count: usize, repeat: usize },
    Method(crate::adapters::http::contract::HttpMethod),
}

const EDGE_CASES_V1: [VariantId; 5] = [
    VariantId::Empty,
    VariantId::LongLowercase,
    VariantId::LongUppercase,
    VariantId::Unicode,
    VariantId::Reserved,
];

const EDGE_CASES: [VariantId; 5] = [
    VariantId::Empty,
    VariantId::LongLowercase,
    VariantId::LongUppercase,
    VariantId::Unicode,
    VariantId::Reserved,
];

const UNCONSTRAINED: [VariantId; 8] = [
    VariantId::Empty,
    VariantId::LongLowercase,
    VariantId::NulByte,
    VariantId::HugeUppercase,
    VariantId::ScriptTag,
    VariantId::SqlQuote,
    VariantId::TemplateSyntax,
    VariantId::NullString,
];

impl VariantId {
    fn json_value(self) -> Option<ReplacementValue> {
        let value = match self {
            Self::Empty => String::new(),
            Self::LongLowercase => "a".repeat(200),
            Self::LongUppercase => "A".repeat(200),
            Self::Unicode => "测试".into(),
            Self::Reserved => "RESERVED".into(),
            Self::NulByte => "\u{0000}".into(),
            Self::HugeUppercase => "A".repeat(65536),
            Self::ScriptTag => "</script>".into(),
            Self::SqlQuote => "' OR '1'='1".into(),
            Self::TemplateSyntax => "${}".into(),
            Self::NullString => "null".into(),
            _ => return None,
        };
        Some(ReplacementValue::JsonString(value))
    }
}

pub(crate) fn envar_catalog(unconstrained: bool) -> Vec<(String, String)> {
    let catalog: &[VariantId] = if unconstrained { &UNCONSTRAINED } else { &EDGE_CASES };
    let mut entries: Vec<(String, String)> = catalog
        .iter()
        .filter(|id| **id != VariantId::NulByte)
        .filter_map(|id| {
            let Some(ReplacementValue::JsonString(text)) = id.json_value() else {
                return None;
            };
            let name = serde_json::to_value(id).ok()?.get("kind")?.as_str()?.to_owned();
            Some((name, text))
        })
        .collect();
    if unconstrained {
        entries.push(("non_unicode".into(), crate::adapters::cli::osvalue::non_unicode()));
    }
    entries
}

const MAX_GENERATED_LENGTH: u64 = 1 << 20;
const MAX_GENERATED_ITEMS: u64 = 1000;

fn field_variants(
    step: &Step,
    descriptor: &PartDescriptor,
    baseline: Option<&ReplacementValue>,
) -> Vec<(VariantId, ReplacementValue)> {
    if descriptor.input_kind != InputKind::JsonField {
        return http_variants(step, descriptor, baseline);
    }
    json_variants(step, descriptor, baseline)
}

pub(crate) fn send_time_flips(
    step: &Step,
    descriptor: &PartDescriptor,
) -> Option<(crate::mutation::text::Alphabet, crate::mutation::text::FlipCount)> {
    let Some(ValueMode::Text(generator)) = descriptor.mutation_mode else {
        return None;
    };
    let flips = generator.flips()?;
    let selector = &descriptor.canonical_selector;
    let every_element = selector.split(['.', ':']).any(|key| key == "*");
    (every_element || step.output_source(selector).is_some()).then_some((generator.alphabet, flips))
}

fn sweep_variants(
    generator: crate::mutation::text::TextGenerator,
    step: &Step,
    descriptor: &PartDescriptor,
    baseline: Option<&ReplacementValue>,
) -> Vec<(VariantId, ReplacementValue)> {
    let key = format!("{}/{}", step.id, descriptor.canonical_selector);
    if let Some((alphabet, flips)) = send_time_flips(step, descriptor) {
        return flips
            .sweep()
            .into_iter()
            .map(|(count, repeat)| {
                let edits = crate::mutation::edit::flip_edits(alphabet, count, repeat, &key);
                (VariantId::Flips { count, repeat }, ReplacementValue::Edited(edits))
            })
            .collect();
    }
    let original = match baseline {
        Some(ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text)) => text.as_str(),
        _ => "",
    };
    generator
        .flip_sweep(original, &key)
        .into_iter()
        .map(|(count, repeat, text)| (VariantId::Flips { count, repeat }, ReplacementValue::JsonString(text)))
        .collect()
}

fn http_variants(
    step: &Step,
    descriptor: &PartDescriptor,
    baseline: Option<&ReplacementValue>,
) -> Vec<(VariantId, ReplacementValue)> {
    let header = descriptor.input_kind == InputKind::HeaderField;
    let as_text = |value: ReplacementValue| -> Option<ReplacementValue> {
        let text = match value {
            ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text) => text,
            ReplacementValue::JsonValue(Value::String(text)) => text,
            ReplacementValue::JsonValue(other) => other.to_string(),
            ReplacementValue::Absent => return Some(ReplacementValue::Absent),
            edited @ ReplacementValue::Edited(_) => return Some(edited),
        };
        if header {
            text.chars()
                .all(crate::mutation::text::header_safe)
                .then_some(ReplacementValue::HeaderAscii(text))
        } else {
            Some(ReplacementValue::JsonString(text))
        }
    };
    for (index, mutator) in step.mutators.iter().enumerate() {
        let MutatorDecl::Http { fields, mode, values, field_schemas, lines, methods, .. } = mutator else {
            continue;
        };
        if !descriptor.uses_mutator(index) {
            continue;
        }
        if !fields.iter().any(|field| field.selector() == descriptor.canonical_selector) {
            continue;
        }
        let catalog: Vec<(VariantId, ReplacementValue)> = match mode {
            ValueMode::EdgeCases => EDGE_CASES.iter().filter_map(|id| Some((*id, id.json_value()?))).collect(),
            ValueMode::Unconstrained => {
                UNCONSTRAINED.iter().filter_map(|id| Some((*id, id.json_value()?))).collect()
            }
            ValueMode::Schema => field_schemas
                .get(&descriptor.canonical_selector)
                .map(schema_variants)
                .unwrap_or_default(),
            ValueMode::Absent => vec![(VariantId::Absent, ReplacementValue::Absent)],
            ValueMode::Text(generator) => sweep_variants(*generator, step, descriptor, baseline),
            ValueMode::Methods => methods
                .iter()
                .map(|method| (VariantId::Method(*method), ReplacementValue::JsonString(method.as_str().into())))
                .collect(),
            ValueMode::Values | ValueMode::Lines => Vec::new(),
        };
        let custom = values
            .iter()
            .enumerate()
            .map(|(index, value)| (VariantId::Custom(index), ReplacementValue::JsonString(value.clone())));
        return catalog
            .into_iter()
            .chain(line_variants(lines.as_ref()))
            .chain(custom)
            .filter_map(|(id, value)| Some((id, as_text(value)?)))
            .collect();
    }
    Vec::new()
}

fn line_variants(lines: Option<&crate::experiment::types::ValueLines>) -> Vec<(VariantId, ReplacementValue)> {
    let Some(lines) = lines else {
        return Vec::new();
    };
    let file = lines.fingerprint();
    lines
        .lines
        .iter()
        .enumerate()
        .map(|(index, line)| (VariantId::Line { line: index + 1, file }, ReplacementValue::JsonString(line.clone())))
        .collect()
}

fn json_variants(
    step: &Step,
    descriptor: &PartDescriptor,
    baseline: Option<&ReplacementValue>,
) -> Vec<(VariantId, ReplacementValue)> {
    let target = match crate::experiment::types::parse_file_selector(&descriptor.canonical_selector) {
        Some((file, field)) => Some((Some(file), field)),
        None => descriptor.canonical_selector.strip_prefix("body.").map(|field| (None, field)),
    };
    let Some((target_file, field)) = target else {
        return Vec::new();
    };
    for (index, mutator) in step.mutators.iter().enumerate() {
        let MutatorDecl::Json {
            fields,
            mode,
            values,
            field_schemas,
            lines,
            file,
            ..
        } = mutator
        else {
            continue;
        };
        if !descriptor.uses_mutator(index) {
            continue;
        }
        if file.as_ref().map(|file| file.file.as_str()) != target_file {
            continue;
        }
        if !fields.iter().flatten().any(|candidate| candidate == field) {
            continue;
        }
        let static_catalog = |catalog: &[VariantId]| -> Vec<(VariantId, ReplacementValue)> {
            catalog
                .iter()
                .filter_map(|id| Some((*id, id.json_value()?)))
                .collect()
        };
        let mut variants = match mode {
            ValueMode::EdgeCases => static_catalog(&EDGE_CASES),
            ValueMode::Unconstrained => static_catalog(&UNCONSTRAINED),
            ValueMode::Schema => field_schemas
                .get(field)
                .map(schema_variants)
                .unwrap_or_default(),
            ValueMode::Text(generator) => sweep_variants(*generator, step, descriptor, baseline),
            ValueMode::Absent | ValueMode::Values | ValueMode::Lines | ValueMode::Methods => Vec::new(),
        };
        variants.extend(line_variants(lines.as_ref()));
        variants.extend(values.iter().enumerate().map(|(index, value)| {
            let value = match value {
                Value::String(text) => ReplacementValue::JsonString(text.clone()),
                other => ReplacementValue::JsonValue(other.clone()),
            };
            (VariantId::Custom(index), value)
        }));
        return variants;
    }
    Vec::new()
}

fn schema_variants(field: &FieldSchema) -> Vec<(VariantId, ReplacementValue)> {
    use VariantId::*;
    let schema = &field.schema;
    let types: Vec<&str> = match schema.get("type") {
        Some(Value::String(kind)) => vec![kind.as_str()],
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let has = |kind: &str| types.contains(&kind);
    let numeric = has("integer") || has("number");
    let integer_only = has("integer") && !has("number");
    let json = ReplacementValue::JsonValue;
    let text = |value: String| ReplacementValue::JsonString(value);
    let unsigned = |key: &str| schema.get(key).and_then(Value::as_u64);

    let mut out = Vec::new();
    if field.required {
        out.push((MissingField, ReplacementValue::Absent));
    }
    if !types.is_empty() {
        if !has("null") {
            out.push((NullValue, json(Value::Null)));
        }
        if !has("string") {
            out.push((WrongTypeString, json(Value::from("nadir"))));
        }
        if !numeric {
            out.push((WrongTypeNumber, json(Value::from(12345))));
        }
        if !has("boolean") {
            out.push((WrongTypeBoolean, json(Value::Bool(true))));
        }
        if !has("array") {
            out.push((WrongTypeArray, json(Value::Array(Vec::new()))));
        }
        if !has("object") {
            out.push((WrongTypeObject, json(Value::Object(Default::default()))));
        }
    }
    if has("string") {
        if let Some(min) = unsigned("minLength").filter(|min| *min >= 1) {
            out.push((TooShort, text("a".repeat(min as usize - 1))));
        }
        if let Some(max) = unsigned("maxLength").filter(|max| *max < MAX_GENERATED_LENGTH) {
            out.push((AtMaxLength, text("a".repeat(max as usize))));
            out.push((OverMaxLength, text("a".repeat(max as usize + 1))));
        }
        if let Some(format) = schema.get("format").and_then(Value::as_str) {
            out.push((BadFormat, text(format!("not-a-valid-{format}"))));
        }
    }
    if numeric {
        let exclusive_min = schema.get("exclusiveMinimum");
        let exclusive_max = schema.get("exclusiveMaximum");
        let below = match (exclusive_min.filter(|bound| bound.is_number()), schema.get("minimum")) {
            (Some(bound), _) => Some(bound.clone()),
            (None, Some(min)) if exclusive_min == Some(&Value::Bool(true)) => Some(min.clone()),
            (None, Some(min)) => offset(min, -1),
            (None, None) => None,
        };
        let above = match (exclusive_max.filter(|bound| bound.is_number()), schema.get("maximum")) {
            (Some(bound), _) => Some(bound.clone()),
            (None, Some(max)) if exclusive_max == Some(&Value::Bool(true)) => Some(max.clone()),
            (None, Some(max)) => offset(max, 1),
            (None, None) => None,
        };
        let has_lower_bound = below.is_some();
        if let Some(value) = below {
            out.push((BelowMinimum, json(value)));
        }
        if let Some(value) = above {
            out.push((AboveMaximum, json(value)));
        }
        if !has_lower_bound {
            out.push((NegativeOne, json(Value::from(-1))));
        }
        if integer_only {
            out.push((Fraction, json(Value::from(1.5))));
            out.push((IntegerOverflow, json(Value::from(u64::MAX))));
        } else {
            out.push((HugeNumber, json(Value::from(f64::MAX))));
        }
    }
    if has("array") {
        if unsigned("minItems").is_some_and(|min| min >= 1) {
            out.push((EmptyArray, json(Value::Array(Vec::new()))));
        }
        if let Some(max) = unsigned("maxItems").filter(|max| *max < MAX_GENERATED_ITEMS) {
            out.push((OverMaxItems, json(Value::Array(vec![Value::Null; max as usize + 1]))));
        }
    }
    if has("object")
        && schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| !required.is_empty())
    {
        out.push((EmptyObject, json(Value::Object(Default::default()))));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        let outsider = if allowed.iter().all(Value::is_number) {
            Value::from(987_654_321)
        } else {
            Value::from("nadir-not-in-enum")
        };
        if !allowed.contains(&outsider) {
            let value = match outsider {
                Value::String(outsider) => text(outsider),
                other => json(other),
            };
            out.push((NotInEnum, value));
        }
    }
    out
}

fn offset(bound: &Value, delta: i64) -> Option<Value> {
    if let Some(integer) = bound.as_i64() {
        return Some(Value::from(integer.saturating_add(delta)));
    }
    bound.as_f64().map(|float| Value::from(float + delta as f64))
}

pub(crate) fn file_sha256(step: &Step, selector: &str) -> Option<String> {
    let (file, _) = crate::experiment::types::parse_file_selector(selector)?;
    step.mutators.iter().find_map(|mutator| match mutator {
        MutatorDecl::Json { file: Some(json), .. } if json.file == file => Some(json.sha256.clone()),
        _ => None,
    })
}

impl RegressionVariant {
    pub(crate) fn name(&self) -> String {
        match &self.identity {
            VariantIdentity::Stable { variant_id: VariantId::Line { line, .. } } => format!("line {line}"),
            VariantIdentity::Stable { variant_id: VariantId::Flips { count, repeat } } => {
                crate::mutation::text::sweep_case_name(*count, *repeat)
            }
            VariantIdentity::Stable { variant_id: VariantId::Method(method) } => method.as_str().to_owned(),
            VariantIdentity::Stable { variant_id: VariantId::Custom(index) | VariantId::Header(index) } => {
                format!("value {}", index + 1)
            }
            VariantIdentity::Stable { variant_id } => serde_json::to_value(variant_id)
                .ok()
                .and_then(|value| value.get("kind")?.as_str().map(str::to_owned))
                .unwrap_or_default(),
            VariantIdentity::Legacy { choice } => format!("choice {choice}"),
        }
    }

    pub(crate) fn saved_line(&self) -> Option<usize> {
        match self.identity {
            VariantIdentity::Stable { variant_id: VariantId::Line { line, .. } } => Some(line),
            _ => None,
        }
    }

    #[cfg(test)]
    fn from_replacement(
        experiment: &Experiment,
        descriptor: &PartDescriptor,
        value: &ReplacementValue,
        baseline: Option<&ReplacementValue>,
    ) -> Option<Self> {
        let step = experiment
            .steps
            .iter()
            .find(|step| step.id == descriptor.step_id)?;
        let variant_id = field_variants(step, descriptor, baseline)
            .into_iter()
            .find(|(_, candidate)| candidate == value)?
            .0;
        Some(Self::from_catalog_entry(
            descriptor,
            variant_id,
            file_sha256(step, &descriptor.canonical_selector),
        ))
    }

    fn from_catalog_entry(
        descriptor: &PartDescriptor,
        variant_id: VariantId,
        file_sha256: Option<String>,
    ) -> Self {
        Self {
            step_id: descriptor.step_id.clone(),
            selector: descriptor.canonical_selector.clone(),
            identity: VariantIdentity::Stable { variant_id },
            file_sha256,
            mutator: descriptor.mutator_index,
        }
    }

    pub(crate) fn expects_rejection(&self) -> bool {
        use VariantId::*;
        matches!(
            self.identity,
            VariantIdentity::Stable {
                variant_id: MissingField
                    | NullValue
                    | WrongTypeString
                    | WrongTypeNumber
                    | WrongTypeBoolean
                    | WrongTypeArray
                    | WrongTypeObject
                    | TooShort
                    | OverMaxLength
                    | BadFormat
                    | NotInEnum
                    | BelowMinimum
                    | AboveMaximum
                    | Fraction
                    | IntegerOverflow
                    | HugeNumber
                    | EmptyArray
                    | OverMaxItems
                    | EmptyObject
            }
        )
    }

    pub(crate) fn resolve(
        &self,
        experiment: &Experiment,
        artifact_version: u32,
        baseline: impl Fn(&Step, &str) -> Option<ReplacementValue>,
    ) -> Option<ReplacementValue> {
        let step = experiment
            .steps
            .iter()
            .find(|step| step.id == self.step_id)?;
        build_descriptors(experiment)
            .into_iter()
            .filter(|descriptor| {
                descriptor.step_id == self.step_id
                    && descriptor.canonical_selector == self.selector
                    && self.mutator.is_none_or(|mutator| descriptor.mutator_index == Some(mutator))
            })
            .find_map(|descriptor| {
                let id = match (&self.identity, artifact_version, descriptor.input_kind) {
                    (VariantIdentity::Stable { variant_id: VariantId::Header(option) }, 2, _)
                    | (VariantIdentity::Legacy { choice: option }, 1, InputKind::HeaderField) => {
                        VariantId::Custom(*option)
                    }
                    (VariantIdentity::Stable { variant_id }, 2, _) => *variant_id,
                    (VariantIdentity::Legacy { choice }, 1, InputKind::JsonField) => {
                        *EDGE_CASES_V1.get(*choice)?
                    }
                    _ => return None,
                };
                field_variants(step, &descriptor, baseline(step, &descriptor.canonical_selector).as_ref())
                    .into_iter()
                    .find(|(candidate, _)| *candidate == id)
                    .map(|(_, value)| value)
            })
    }
}

pub struct VariantGenerator;

pub(crate) struct VariantSelection {
    descriptors: Vec<PartDescriptor>,
    selected: Vec<SelectedVariant>,
    pub(crate) total: usize,
}

struct SelectedVariant {
    descriptor_index: usize,
    id: VariantId,
    value: ReplacementValue,
    file_sha256: Option<String>,
}

impl VariantSelection {
    pub(crate) fn into_variants(self) -> impl Iterator<Item = (RegressionVariant, ReplacementValue)> {
        let Self { descriptors, selected, .. } = self;
        selected.into_iter().map(move |entry| {
            let descriptor = &descriptors[entry.descriptor_index];
            let replay = RegressionVariant::from_catalog_entry(descriptor, entry.id, entry.file_sha256);
            (replay, entry.value)
        })
    }
}

impl VariantGenerator {
    pub fn enumerate(experiment: &Experiment, contract: Option<&ResolvedContract>) -> Vec<CasePlan> {
        Self::enumerate_with(experiment, |step, selector| baseline_value(contract?, step, selector))
    }

    pub(crate) fn enumerate_with(
        experiment: &Experiment,
        baseline: impl Fn(&Step, &str) -> Option<ReplacementValue>,
    ) -> Vec<CasePlan> {
        let descriptors = build_descriptors(experiment);
        let mut plans = Vec::new();
        visit_catalog(experiment, &descriptors, baseline, |index, _, _, value| {
            let mut replacements = vec![None; descriptors.len()];
            replacements[index] = Some(value.clone());
            plans.push(CasePlan {
                descriptors: descriptors.clone(),
                replacements,
            });
        });
        plans
    }

    pub(crate) fn select(
        experiment: &Experiment,
        slots: usize,
        baseline: impl Fn(&Step, &str) -> Option<ReplacementValue>,
    ) -> VariantSelection {
        let descriptors = build_descriptors(experiment);
        let mut selected = Vec::new();
        let mut total = 0usize;
        visit_catalog(experiment, &descriptors, baseline, |index, step, id, value| {
            total = total.saturating_add(1);
            if selected.len() < slots {
                selected.push(SelectedVariant {
                    descriptor_index: index,
                    id,
                    value: value.clone(),
                    file_sha256: file_sha256(step, &descriptors[index].canonical_selector),
                });
            }
        });
        VariantSelection { descriptors, selected, total }
    }
}

fn visit_catalog(
    experiment: &Experiment,
    descriptors: &[PartDescriptor],
    baseline: impl Fn(&Step, &str) -> Option<ReplacementValue>,
    mut visit: impl FnMut(usize, &Step, VariantId, &ReplacementValue),
) {
    for (index, descriptor) in descriptors.iter().enumerate() {
        let step = experiment
            .steps
            .iter()
            .find(|step| step.id == descriptor.step_id)
            .expect("descriptor references unknown step");
        let baseline = baseline(step, &descriptor.canonical_selector);
        let catalog = field_variants(step, descriptor, baseline.as_ref());
        let mut seen = HashSet::new();
        for (id, value) in &catalog {
            if baseline.as_ref() != Some(value) && seen.insert(value) {
                visit(index, step, *id, value);
            }
        }
    }
}

pub(crate) fn build_descriptors(experiment: &Experiment) -> Vec<PartDescriptor> {
    let mut descriptors = Vec::new();

    for step in &experiment.steps {
        let bound_fields: HashSet<String> = step
            .bindings
            .iter()
            .filter_map(|b| match &b.selector {
                crate::experiment::selectors::InputSelector::BodyField(path)
                    if step.output_source(&b.selector.to_string()).is_none() =>
                {
                    Some(path.join("."))
                }
                _ => None,
            })
            .collect();

        for (mutator_index, mutator) in step.mutators.iter().enumerate() {
            match mutator {
                MutatorDecl::Malform { .. } | MutatorDecl::EnvFile { .. } | MutatorDecl::Body { .. } => {}
                MutatorDecl::Envar { variables, .. } => {
                    for variable in variables {
                        let mode = match variable.rule {
                            crate::experiment::types::EnvarVariableRule::Text(generator) => ValueMode::Text(generator),
                            _ => continue,
                        };
                        descriptors.push(PartDescriptor {
                            step_id: step.id.clone(),
                            canonical_selector: variable.name.clone(),
                            input_kind: InputKind::EnvVar,
                            representation: ValueRepresentation::JsonString,
                            mutation_mode: Some(mode),
                            mutator_index: Some(mutator_index),
                        });
                    }
                }
                MutatorDecl::Json { fields, mode, file, .. } => {
                    let field_list = fields.clone().unwrap_or_default();
                    for field in &field_list {
                        let canonical = match file {
                            Some(file) => crate::experiment::types::file_selector(&file.file, field),
                            None => format!("body.{}", field),
                        };
                        if bound_fields.contains(field) {
                            continue;
                        }
                        descriptors.push(PartDescriptor {
                            step_id: step.id.clone(),
                            canonical_selector: canonical,
                            input_kind: InputKind::JsonField,
                            representation: ValueRepresentation::JsonString,
                            mutation_mode: Some(*mode),
                            mutator_index: Some(mutator_index),
                        });
                    }
                }
                MutatorDecl::Http { fields, mode, .. } => {
                    for field in fields {
                        let (input_kind, representation) = match field {
                            HttpField::Header(_) => (InputKind::HeaderField, ValueRepresentation::HeaderAscii),
                            HttpField::Path(_) => (InputKind::PathField, ValueRepresentation::JsonString),
                            HttpField::Method => (InputKind::Method, ValueRepresentation::JsonString),
                        };
                        descriptors.push(PartDescriptor {
                            step_id: step.id.clone(),
                            canonical_selector: field.selector(),
                            input_kind,
                            representation,
                            mutation_mode: Some(*mode),
                            mutator_index: Some(mutator_index),
                        });
                    }
                }
            }
        }
    }

    descriptors
}

fn enumerate_values_for_descriptor(
    step: &Step,
    descriptor: &PartDescriptor,
    baseline: Option<&ReplacementValue>,
) -> Vec<ReplacementValue> {
    field_variants(step, descriptor, baseline).into_iter().map(|(_, value)| value).collect()
}

fn collect_baseline_values(
    experiment: &Experiment,
    baseline: impl Fn(&Step, &str) -> Option<ReplacementValue>,
    descriptors: &[PartDescriptor],
) -> HashMap<usize, ReplacementValue> {
    descriptors
        .iter()
        .enumerate()
        .filter_map(|(index, descriptor)| {
            let step = experiment.steps.iter().find(|step| step.id == descriptor.step_id)?;
            let value = baseline(step, &descriptor.canonical_selector)?;
            Some((index, value))
        })
        .collect()
}

pub fn build_token_dictionary(experiment: &Experiment) -> Vec<Vec<u8>> {
    let mut tokens: Vec<Vec<u8>> = Vec::new();
    let max_tokens = 1024;
    let max_token_size = 256;

    for step in &experiment.steps {
        for mutator in &step.mutators {
            match mutator {
                MutatorDecl::Malform { .. } | MutatorDecl::EnvFile { .. } | MutatorDecl::Body { .. } => {}
                MutatorDecl::Envar { .. } => {}
                MutatorDecl::Http { values, .. } => {
                    for v in values {
                        let bytes = v.as_bytes().to_vec();
                        if bytes.len() <= max_token_size && tokens.len() < max_tokens {
                            tokens.push(bytes);
                        }
                    }
                }
                MutatorDecl::Json { .. } => {
                    let common = [
                        "null",
                        "true",
                        "false",
                        "0",
                        "\"\"",
                        "{}",
                        "[]",
                        "\"admin\"",
                        "\"root\"",
                        "\"test\"",
                    ];
                    for t in &common {
                        let bytes = t.as_bytes().to_vec();
                        if tokens.len() < max_tokens {
                            tokens.push(bytes);
                        }
                    }
                }
            }
        }
    }

    tokens.truncate(max_tokens);
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envar_catalogs_are_the_shared_ones_without_nul() {
        let names = |unconstrained| envar_catalog(unconstrained).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        assert_eq!(names(false), ["empty", "long_lowercase", "long_uppercase", "unicode", "reserved"]);
        assert_eq!(
            names(true),
            ["empty", "long_lowercase", "huge_uppercase", "script_tag", "sql_quote", "template_syntax", "null_string", "non_unicode"]
        );
        use std::os::unix::ffi::OsStrExt;
        assert!(envar_catalog(true).iter().all(|(_, value)| !crate::adapters::cli::osvalue::decode(value).as_bytes().contains(&0)));
        assert_eq!(envar_catalog(true)[2].1.len(), 65536);
    }
    use crate::adapters::http::contract;
    use crate::config;
    use crate::experiment;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn examples_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples")
    }

    fn http_experiment(mutators: &str) -> Experiment {
        let directory = std::env::temp_dir().join(format!("nadir-http-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("openapi.yaml"), r#"
openapi: 3.1.0
info: {title: t, version: "1"}
paths:
  /items/{id}:
    get:
      operationId: getItem
      parameters:
        - {name: id, in: path, required: true, schema: {type: string, maxLength: 4}}
        - {name: X-Level, in: header, required: true, schema: {type: integer, enum: [1, 2]}}
      responses: {"200": {description: OK}}
"#).unwrap();
        std::fs::write(directory.join("experiment.yaml"), format!(r#"
version: 1
experiment:
  name: http
  max_cases: 100
  adapters:
    http: {{base_url: "http://127.0.0.1:9", openapi: ./openapi.yaml}}
  steps:
    - id: item
      adapter: http
      operation_id: getItem
      bind: {{path.id: abc, header.X-Level: "1"}}
      cases:
        mutators:
{mutators}
"#)).unwrap();
        let resolved = config::load_resolved(&directory.join("experiment.yaml")).unwrap();
        let _ = std::fs::remove_dir_all(&directory);
        Arc::try_unwrap(resolved.experiment).unwrap_or_else(|shared| (*shared).clone())
    }

    fn variants_for(experiment: &Experiment, selector: &str) -> Vec<(VariantId, ReplacementValue)> {
        let descriptor = build_descriptors(experiment)
            .into_iter()
            .find(|descriptor| descriptor.canonical_selector == selector)
            .unwrap();
        field_variants(&experiment.steps[0], &descriptor, None)
    }

    #[test]
    fn http_catalogs_follow_what_each_location_can_carry() {
        let experiment = http_experiment(r#"
          - use: http
            fields: [header.X-Trace, path.id]
            mode: unconstrained
            values: ["../x"]"#);
        let header = variants_for(&experiment, "header.X-Trace");
        assert!(header.iter().all(|(id, value)| *id != VariantId::NulByte
            && matches!(value, ReplacementValue::HeaderAscii(_))));
        assert!(header.contains(&(VariantId::Custom(0), ReplacementValue::HeaderAscii("../x".into()))));
        let path = variants_for(&experiment, "path.id");
        assert!(path.contains(&(VariantId::NulByte, ReplacementValue::JsonString("\u{0}".into()))));
        assert_eq!(path.len(), header.len() + 1);
    }

    #[test]
    fn http_schema_mode_uses_the_parameter_schema_and_bound_values_mutate() {
        let experiment = http_experiment(r#"
          - use: http
            fields: [header.X-Level, path.id]
            mode: schema
          - use: http
            fields: [header.X-Gone]
            mode: absent"#);
        let level = variants_for(&experiment, "header.X-Level");
        let text = |value: &str| ReplacementValue::HeaderAscii(value.into());
        assert!(level.contains(&(VariantId::MissingField, ReplacementValue::Absent)));
        assert!(level.contains(&(VariantId::WrongTypeString, text("nadir"))));
        assert!(level.contains(&(VariantId::NullValue, text("null"))));
        assert!(level.contains(&(VariantId::NotInEnum, text("987654321"))));
        let path = variants_for(&experiment, "path.id");
        assert!(path.contains(&(VariantId::OverMaxLength, ReplacementValue::JsonString("aaaaa".into()))));
        assert_eq!(variants_for(&experiment, "header.X-Gone"), vec![(VariantId::Absent, ReplacementValue::Absent)]);
        let plans = VariantGenerator::enumerate_with(&experiment, |_, _| None);
        assert_eq!(plans.len(), level.len() + path.len() + 1);
    }

    #[test]
    fn each_mutator_of_a_part_uses_its_own_catalog() {
        let experiment = http_experiment(r#"
          - use: http
            fields: [header.X-Trace]
            mode: absent
          - use: http
            fields: [header.X-Trace]
            mode: values
            values: ["kept"]"#);
        let catalogs: Vec<Vec<ReplacementValue>> = build_descriptors(&experiment)
            .iter()
            .filter(|descriptor| descriptor.canonical_selector == "header.X-Trace")
            .map(|descriptor| enumerate_values_for_descriptor(&experiment.steps[0], descriptor, None))
            .collect();
        assert_eq!(catalogs, vec![
            vec![ReplacementValue::Absent],
            vec![ReplacementValue::HeaderAscii("kept".into())],
        ]);
        let plans = VariantGenerator::enumerate_with(&experiment, |_, _| None);
        assert_eq!(plans.len(), 2);
        for slots in [0, 1, 2] {
            let selection = VariantGenerator::select(&experiment, slots, |_, _| None);
            assert_eq!(selection.total, plans.len());
            let retained: Vec<_> = selection.into_variants().collect();
            assert_eq!(retained.len(), slots);
            for ((replay, value), plan) in retained.iter().zip(&plans) {
                assert_eq!(plan.replacements.iter().flatten().next(), Some(value));
                assert_eq!(replay.resolve(&experiment, 2, |_, _| None).as_ref(), Some(value));
            }
        }
    }

    #[test]
    fn records_saved_by_use_headers_still_replay() {
        let experiment = http_experiment(r#"
          - use: headers
            fields: [X-Old]
            values: ["a", "b"]"#);
        let saved: RegressionVariant = serde_json::from_value(serde_json::json!({
            "step_id": "item", "selector": "header.X-Old", "variant_id": {"kind": "header", "option": 1}
        })).unwrap();
        assert_eq!(saved.resolve(&experiment, 2, |_, _| None), Some(ReplacementValue::HeaderAscii("b".into())));
        let legacy: RegressionVariant = serde_json::from_value(serde_json::json!({
            "step_id": "item", "selector": "header.X-Old", "choice": 0
        })).unwrap();
        assert_eq!(legacy.resolve(&experiment, 1, |_, _| None), Some(ReplacementValue::HeaderAscii("a".into())));
    }

    fn load_experiment(name: &str) -> Experiment {
        let path = examples_dir().join(format!("{}/experiment.yaml", name));
        let raw = config::load(&path).unwrap();
        let openapi_path = examples_dir().join("create-record/openapi.yaml");
        let contract = contract::load_contract(&openapi_path).unwrap();
        let mut contracts = HashMap::new();
        contracts.insert("./openapi.yaml".into(), contract.clone());
        contracts.insert("../create-record/openapi.yaml".into(), contract);
        experiment::resolve_experiment(raw, &contracts, &examples_dir()).unwrap()
    }

    fn create_record_contract() -> ResolvedContract {
        contract::load_contract(&examples_dir().join("create-record/openapi.yaml")).unwrap()
    }

    #[test]
    fn resolves_named_catalog_entry_independently_of_legacy_position() {
        let experiment = load_experiment("create-record");
        let v2: RegressionVariant = serde_json::from_value(serde_json::json!({
            "step_id": "post_record", "selector": "body.title",
            "variant_id": { "kind": "long_uppercase" }
        }))
        .unwrap();
        let v1: RegressionVariant = serde_json::from_value(serde_json::json!({
            "step_id": "post_record", "selector": "body.title", "choice": 2
        }))
        .unwrap();
        let expected = Some(ReplacementValue::JsonString("A".repeat(200)));
        assert_eq!(v2.resolve(&experiment, 2, |_, _| None), expected);
        assert_eq!(v1.resolve(&experiment, 1, |_, _| None), expected);
        assert_eq!(v1.resolve(&experiment, 2, |_, _| None), None);
    }

    #[test]
    fn test_enumerates_json_values() {
        let exp = load_experiment("create-record");
        let contract = create_record_contract();
        let plans = VariantGenerator::enumerate(&exp, Some(&contract));

        let has_title_variant = plans.iter().any(|p| {
            p.descriptors
                .iter()
                .any(|d| d.canonical_selector == "body.title")
        });
        assert!(
            has_title_variant || plans.is_empty(),
            "expected title variants (or empty if all skip)"
        );
    }

    #[test]
    fn test_enumerates_headers() {
        let exp = load_experiment("create-record");
        let contract = create_record_contract();
        let plans = VariantGenerator::enumerate(&exp, Some(&contract));

        let has_header_variant = plans.iter().any(|p| {
            p.descriptors
                .iter()
                .any(|d| d.canonical_selector == "header.Accept-Language")
        });
        assert!(has_header_variant);
    }

    #[test]
    fn test_skips_bound_fields() {
        let exp = load_experiment("create-record");
        let contract = create_record_contract();
        let plans = VariantGenerator::enumerate(&exp, Some(&contract));

        for plan in &plans {
            for desc in &plan.descriptors {
                assert!(
                    !desc.canonical_selector.contains("template_id"),
                    "bound field template_id should not be mutable"
                );
                assert!(
                    !desc.canonical_selector.contains("reference"),
                    "bound field reference should not be mutable"
                );
            }
        }
    }

    #[test]
    fn test_token_dictionary_size_limit() {
        let exp = load_experiment("create-record");
        let tokens = build_token_dictionary(&exp);
        assert!(
            tokens.len() <= 1024,
            "dictionary too large: {}",
            tokens.len()
        );
    }

    #[test]
    fn test_token_dictionary_contains_expected() {
        let exp = load_experiment("create-record");
        let tokens = build_token_dictionary(&exp);
        let has_en = tokens.iter().any(|t| t == b"en");
        let has_es = tokens.iter().any(|t| t == b"es");
        assert!(has_en || has_es, "dictionary should contain header values");
    }

    #[test]
    fn test_skips_values_equal_to_the_request_example() {
        let mut exp = load_experiment("create-record");
        let contract = create_record_contract();
        let title_variants = |exp: &Experiment| {
            VariantGenerator::enumerate(exp, Some(&contract))
                .iter()
                .filter(|plan| {
                    plan.descriptors
                        .iter()
                        .zip(&plan.replacements)
                        .any(|(d, r)| r.is_some() && d.canonical_selector == "body.title")
                })
                .count()
        };
        assert_eq!(title_variants(&exp), 5);

        let step = exp.steps.iter_mut().find(|step| step.id == "post_record")
            .unwrap();
        let crate::experiment::types::StepTarget::Http(http) = &mut step.target else {
            panic!("post_record is an http step");
        };
        http.body_example = Some(serde_json::json!({"title": "RESERVED"}));
        assert_eq!(title_variants(&exp), 4);
    }

    #[test]
    fn unconstrained_values_round_trip_through_stable_names() {
        let experiment = load_experiment("fuzz-probe");
        let descriptor = build_descriptors(&experiment).remove(0);
        assert_eq!(descriptor.mutation_mode, Some(ValueMode::Unconstrained));
        let step = &experiment.steps[0];
        let values = enumerate_values_for_descriptor(step, &descriptor, None);
        assert_eq!(values.len(), 8);
        let mut names = Vec::new();
        for value in &values {
            let variant = RegressionVariant::from_replacement(&experiment, &descriptor, value, None)
                .unwrap_or_else(|| panic!("no stable name for {value:?}"));
            let saved = serde_json::to_value(&variant).unwrap();
            names.push(saved["variant_id"]["kind"].as_str().unwrap().to_owned());
            let loaded: RegressionVariant = serde_json::from_value(saved).unwrap();
            assert_eq!(loaded.resolve(&experiment, 2, |_, _| None).as_ref(), Some(value));
        }
        assert_eq!(
            names,
            [
                "empty", "long_lowercase", "nul_byte", "huge_uppercase",
                "script_tag", "sql_quote", "template_syntax", "null_string"
            ]
        );
        let foreign: RegressionVariant = serde_json::from_value(serde_json::json!({
            "step_id": "probe", "selector": "body.value",
            "variant_id": { "kind": "unicode" }
        }))
        .unwrap();
        assert_eq!(foreign.resolve(&experiment, 2, |_, _| None), None);
    }

    fn names(field: FieldSchema) -> Vec<String> {
        schema_variants(&field)
            .into_iter()
            .map(|(id, _)| {
                serde_json::to_value(id).unwrap()["kind"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    fn value_of(field: FieldSchema, name: &str) -> ReplacementValue {
        schema_variants(&field)
            .into_iter()
            .find(|(id, _)| serde_json::to_value(id).unwrap()["kind"] == name)
            .unwrap_or_else(|| panic!("no {name}"))
            .1
    }

    fn field(schema: Value, required: bool) -> FieldSchema {
        FieldSchema { schema, required }
    }

    #[test]
    fn schema_variants_for_strings() {
        let title = field(
            serde_json::json!({"type": "string", "minLength": 2, "maxLength": 4, "format": "email"}),
            true,
        );
        assert_eq!(
            names(title.clone()),
            [
                "missing_field", "null_value", "wrong_type_number", "wrong_type_boolean",
                "wrong_type_array", "wrong_type_object", "too_short", "at_max_length",
                "over_max_length", "bad_format"
            ]
        );
        assert_eq!(value_of(title.clone(), "missing_field"), ReplacementValue::Absent);
        assert_eq!(value_of(title.clone(), "too_short"), ReplacementValue::JsonString("a".into()));
        assert_eq!(value_of(title.clone(), "at_max_length"), ReplacementValue::JsonString("aaaa".into()));
        assert_eq!(value_of(title.clone(), "over_max_length"), ReplacementValue::JsonString("aaaaa".into()));
        assert_eq!(
            value_of(title, "bad_format"),
            ReplacementValue::JsonString("not-a-valid-email".into())
        );

        let status = field(serde_json::json!({"type": ["string", "null"], "enum": ["a", "b"]}), false);
        let names = names(status.clone());
        assert!(!names.contains(&"missing_field".to_string()));
        assert!(!names.contains(&"null_value".to_string()));
        assert_eq!(
            value_of(status, "not_in_enum"),
            ReplacementValue::JsonString("nadir-not-in-enum".into())
        );
    }

    #[test]
    fn schema_variants_for_numbers_arrays_and_objects() {
        let json = ReplacementValue::JsonValue;
        let count = field(serde_json::json!({"type": "integer", "minimum": 1, "maximum": 10}), false);
        assert_eq!(value_of(count.clone(), "below_minimum"), json(Value::from(0)));
        assert_eq!(value_of(count.clone(), "above_maximum"), json(Value::from(11)));
        assert_eq!(value_of(count.clone(), "fraction"), json(Value::from(1.5)));
        assert_eq!(value_of(count.clone(), "integer_overflow"), json(Value::from(u64::MAX)));
        assert!(!names(count).contains(&"negative_one".to_string()));

        let ratio = field(serde_json::json!({"type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 1}), false);
        assert_eq!(value_of(ratio.clone(), "below_minimum"), json(Value::from(0)));
        assert_eq!(value_of(ratio.clone(), "above_maximum"), json(Value::from(1)));
        assert_eq!(value_of(ratio, "huge_number"), json(Value::from(f64::MAX)));

        let unbounded = field(serde_json::json!({"type": "number"}), false);
        assert_eq!(value_of(unbounded, "negative_one"), json(Value::from(-1)));

        let tags = field(serde_json::json!({"type": "array", "minItems": 1, "maxItems": 2}), false);
        assert_eq!(value_of(tags.clone(), "empty_array"), json(serde_json::json!([])));
        assert_eq!(value_of(tags, "over_max_items"), json(serde_json::json!([null, null, null])));

        let metadata = field(serde_json::json!({"type": "object", "required": ["source"]}), false);
        assert_eq!(value_of(metadata, "empty_object"), json(serde_json::json!({})));

        assert_eq!(names(field(serde_json::json!({}), true)), ["missing_field"]);
    }

    #[test]
    fn schema_mode_reads_nested_field_schemas_and_custom_values() {
        let mut experiment = load_experiment("create-record");
        let step = experiment.steps.iter_mut().find(|step| step.id == "post_record").unwrap();
        step.bindings.retain(|binding| binding.selector.to_string() != "body.metadata.source");
        step.mutators = vec![MutatorDecl::Json {
            fields: Some(vec!["metadata.source".into()]),
            mode: ValueMode::Schema,
            values: vec![Value::from("custom"), serde_json::json!({"k": 1})],
            lines: None,
            file: None,
            expect: None,
            field_schemas: [(
                "metadata.source".to_string(),
                field(serde_json::json!({"type": "string", "minLength": 1}), true),
            )]
            .into_iter()
            .collect(),
        }];
        let descriptor = build_descriptors(&experiment)
            .into_iter()
            .find(|d| d.canonical_selector == "body.metadata.source")
            .unwrap();
        let step = experiment.steps.iter().find(|step| step.id == "post_record").unwrap();
        let values = enumerate_values_for_descriptor(step, &descriptor, None);
        assert_eq!(values.first(), Some(&ReplacementValue::Absent));
        assert_eq!(values[values.len() - 2], ReplacementValue::JsonString("custom".into()));
        assert_eq!(values.last(), Some(&ReplacementValue::JsonValue(serde_json::json!({"k": 1}))));
        for value in &values {
            let variant = RegressionVariant::from_replacement(&experiment, &descriptor, value, None).unwrap();
            assert_eq!(variant.resolve(&experiment, 2, |_, _| None).as_ref(), Some(value));
            let saved = serde_json::to_value(&variant).unwrap();
            let rejects = !matches!(saved["variant_id"]["kind"].as_str(), Some("custom"));
            assert_eq!(variant.expects_rejection(), rejects, "{saved}");
        }
    }
    #[test]
    fn test_detects_unchanged() {
        let exp = load_experiment("create-record");
        let contract = create_record_contract();
        let plans = VariantGenerator::enumerate(&exp, Some(&contract));

        for plan in &plans {
            for (idx, replacement) in plan.replacements.iter().enumerate() {
                if let Some(ReplacementValue::JsonString(ref s)) = replacement {
                    assert_ne!(
                        s, "Default Record",
                        "unchanged value not filtered for descriptor idx {}",
                        idx
                    );
                }
            }
        }
    }
}
