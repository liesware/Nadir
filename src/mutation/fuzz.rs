use serde_json::Value;

use super::{
    build_descriptors, build_token_dictionary, collect_baseline_values,
    enumerate_values_for_descriptor, InputKind, PartDescriptor,
};
use crate::adapters::http::contract::ResolvedContract;
use crate::experiment::types::{Experiment, JsonExample, ValueMode, ReplacementValue};
use super::text::Alphabet;

#[derive(Debug, Clone)]
pub struct KeyMutator {
    pub(crate) key: String,
    pub(crate) alphabet: Alphabet,
    pub(crate) sibling_names: Vec<String>,
    pub(crate) expect_status: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KeyRenameCase {
    pub(crate) action: JsonExample,
    pub(crate) expect_status: Option<u16>,
}

impl KeyRenameCase {
    pub(crate) fn expectation(&self) -> Option<(String, u16)> {
        match &self.action {
            JsonExample::Rename { key, .. } => self.expect_status.map(|status| (key.clone(), status)),
            JsonExample::Syntax { .. } | JsonExample::Edits { .. } => None,
        }
    }
}

const MAX_FIELDS_PER_CASE: usize = 3;
const MAX_TEXT_LENGTH: usize = 100_000;

const TOKENS: &[&str] = &[
    "'", "\"", "\\", "`", "%s%s%s", "%n", "%00", "{{7*7}}", "${7*7}", "<script>",
    "</script>", "../../", "..\\..\\", "\0", "\r\n", "' OR '1'='1", "\"; --", "null",
    "undefined", "NaN", "-1", "0", "2147483648", "9223372036854775808", "1e309", "true",
    "[]", "{}", "😀", "\u{202e}", "\u{feff}", "测试",
];

const CHARACTERS: &[char] = &[
    '\'', '"', '\\', '\0', '\n', '\r', '\t', '<', '>', '&', '%', '$', '{', '}', '/', ';',
    '\u{202e}', '\u{feff}', '\u{7f}', 'é', '测', '😀',
];

fn body_mutator(step: &crate::experiment::types::Step) -> Option<(Alphabet, Option<super::body::EditPlan>, &[usize])> {
    step.mutators.iter().find_map(|mutator| match mutator {
        crate::experiment::types::MutatorDecl::Body { alphabet, plan, byte_sizes, .. } => {
            Some((*alphabet, *plan, byte_sizes.as_slice()))
        }
        _ => None,
    })
}

pub(crate) fn body_cases(step: &crate::experiment::types::Step) -> Vec<super::body::BodyCase> {
    use super::body::{BodyCase, EditPlan};
    let Some((_, plan, byte_sizes)) = body_mutator(step) else { return Vec::new() };
    let flips = match plan {
        Some(EditPlan::Flips(flips)) => flips.sweep(),
        _ => Vec::new(),
    };
    flips
        .into_iter()
        .map(|(count, repeat)| BodyCase::Flips { count, repeat })
        .chain(byte_sizes.iter().map(|&bytes| BodyCase::Size { bytes }))
        .collect()
}

pub(crate) fn body_case(step: &crate::experiment::types::Step, case: super::body::BodyCase) -> Option<FuzzCase> {
    use super::body::BodyCase;
    use super::edit::TextEdit;
    if !body_cases(step).contains(&case) {
        return None;
    }
    let (alphabet, _, _) = body_mutator(step)?;
    let edits = match case {
        BodyCase::Flips { count, repeat } => super::edit::flip_edits(alphabet, count, repeat, &format!("{}/body", step.id)),
        BodyCase::Size { bytes } => vec![TextEdit::Size { bytes }],
    };
    Some(FuzzCase {
        step_id: step.id.clone(),
        replacements: Vec::new(),
        key_rename: Some(KeyRenameCase { action: JsonExample::Edits { edits }, expect_status: None }),
        origins: Vec::new(),
    })
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FuzzCase {
    pub step_id: String,
    pub replacements: Vec<(String, ReplacementValue)>,
    pub key_rename: Option<KeyRenameCase>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<Option<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratorVersion {
    V1,
    V2,
    Derived,
    V3,
}

impl GeneratorVersion {
    pub const CURRENT: Self = Self::V3;

    pub fn number(self) -> u32 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
            Self::Derived => 3,
            Self::V3 => 4,
        }
    }

    pub fn from_number(number: u32) -> Option<Self> {
        match number {
            1 => Some(Self::V1),
            2 => Some(Self::V2),
            3 => Some(Self::Derived),
            4 => Some(Self::V3),
            _ => None,
        }
    }
}

pub fn generate_case(
    experiment: &Experiment,
    contract: Option<&ResolvedContract>,
    seed: u64,
    iteration: u64,
) -> Option<FuzzCase> {
    generate_case_with(experiment, |step, selector| {
        crate::adapters::http::execution::baseline_value(contract?, step, selector)
    }, seed, iteration, GeneratorVersion::CURRENT, None)
}

pub(crate) fn generate_case_with(
    experiment: &Experiment,
    baseline_value: impl Fn(&crate::experiment::types::Step, &str) -> Option<ReplacementValue>,
    seed: u64,
    iteration: u64,
    version: GeneratorVersion,
    max_fields: Option<u16>,
) -> Option<FuzzCase> {
    match version {
        GeneratorVersion::V1 => generate_v1(experiment, baseline_value, seed, iteration),
        GeneratorVersion::V2 => generate_v2(experiment, baseline_value, seed, iteration, max_fields, false),
        GeneratorVersion::V3 => generate_v2(experiment, baseline_value, seed, iteration, max_fields, true),
        GeneratorVersion::Derived => None,
    }
}

fn rename_case(rng: &mut Rng, step: &crate::experiment::types::Step, key: &KeyMutator) -> FuzzCase {
    let destination = loop {
        let length = 4 + rng.below(21);
        let name: String = (0..length).map(|_| key.alphabet.pick(rng)).collect();
        if !key.sibling_names.contains(&name) {
            break name;
        }
    };
    FuzzCase {
        step_id: step.id.clone(),
        replacements: Vec::new(),
        key_rename: Some(KeyRenameCase {
            action: JsonExample::Rename { key: key.key.clone(), destination },
            expect_status: key.expect_status,
        }),
        origins: Vec::new(),
    }
}

fn generate_v2(
    experiment: &Experiment,
    baseline_value: impl Fn(&crate::experiment::types::Step, &str) -> Option<ReplacementValue>,
    seed: u64,
    iteration: u64,
    max_fields: Option<u16>,
    exact_lists: bool,
) -> Option<FuzzCase> {
    let descriptors: Vec<PartDescriptor> = build_descriptors(experiment)
        .into_iter()
        .filter(|descriptor| !exact_lists || explorable(descriptor))
        .collect();
    let keys: Vec<_> = experiment.steps.iter()
        .flat_map(|step| step.key_mutators.iter().map(move |key| (step, key)))
        .collect();
    let bodies: Vec<_> = experiment.steps.iter()
        .flat_map(|step| step.mutators.iter().filter_map(move |mutator| match mutator {
            crate::experiment::types::MutatorDecl::Body { alphabet, plan: Some(plan), file, .. } => {
                Some((step, *alphabet, *plan, file.as_ref().map(|file| file.base.as_str())))
            }
            _ => None,
        }))
        .collect();
    let mut parts: Vec<Vec<usize>> = Vec::new();
    for (index, descriptor) in descriptors.iter().enumerate() {
        let same = parts.iter_mut().find(|part| {
            let known = &descriptors[part[0]];
            known.step_id == descriptor.step_id && known.canonical_selector == descriptor.canonical_selector
        });
        match same {
            Some(part) => part.push(index),
            None => parts.push(vec![index]),
        }
    }
    if parts.is_empty() && keys.is_empty() && bodies.is_empty() {
        return None;
    }
    let mut rng = Rng::for_case(seed, iteration);
    let first = rng.below(parts.len() + keys.len() + bodies.len());
    if let Some(index) = first.checked_sub(parts.len() + keys.len()) {
        let (step, alphabet, plan, file) = bodies[index];
        let mut edits = super::body::generate(&mut rng, alphabet, plan);
        if let Some(base) = file {
            for _ in 0..16 {
                if super::edit::apply(base, &edits) != base {
                    break;
                }
                edits = super::body::generate(&mut rng, alphabet, plan);
            }
        }
        return Some(FuzzCase {
            step_id: step.id.clone(),
            replacements: Vec::new(),
            key_rename: Some(KeyRenameCase {
                action: JsonExample::Edits { edits },
                expect_status: None,
            }),
            origins: Vec::new(),
        });
    }
    if let Some(index) = first.checked_sub(parts.len()) {
        let (step, key) = keys[index];
        return Some(rename_case(&mut rng, step, key));
    }
    let step_id = descriptors[parts[first][0]].step_id.clone();
    let mut candidates: Vec<usize> = (0..parts.len())
        .filter(|&part| descriptors[parts[part][0]].step_id == step_id)
        .collect();
    let limit = max_fields.map_or(candidates.len(), |max| candidates.len().min(usize::from(max).max(1)));
    let count = 1 + rng.below(limit);
    for slot in 0..count {
        let pick = slot + rng.below(candidates.len() - slot);
        candidates.swap(slot, pick);
    }
    let mut chosen = candidates[..count].to_vec();
    chosen.sort_unstable();

    let baseline = collect_baseline_values(experiment, baseline_value, &descriptors);
    let tokens = tokens(experiment);
    let max_path_chars = experiment.protocols.http.as_ref()
        .map_or(crate::experiment::types::DEFAULT_MAX_PATH_CHARS, |http| http.max_path_chars);
    let step = experiment.steps.iter().find(|step| step.id == step_id)?;
    let mut origins = Vec::new();
    let replacements = chosen
        .into_iter()
        .map(|part| {
            let index = parts[part][rng.below(parts[part].len())];
            let descriptor = &descriptors[index];
            let catalog = enumerate_values_for_descriptor(step, descriptor, None);
            let mut value = case_value(&mut rng, step, descriptor, &catalog, baseline.get(&index), &tokens);
            if crate::experiment::types::parse_file_selector(&descriptor.canonical_selector).is_some() {
                for _ in 0..16 {
                    if baseline.get(&index) != Some(&value) {
                        break;
                    }
                    value = random_value(&mut rng, descriptor, &catalog, baseline.get(&index), &tokens);
                }
            }
            origins.push(descriptor.mutator_index);
            (descriptor.canonical_selector.clone(), sendable_path(descriptor, value, max_path_chars))
        })
        .collect();
    let origins = if exact_lists { origins } else { Vec::new() };
    Some(FuzzCase { step_id, replacements, key_rename: None, origins })
}

impl FuzzCase {
    pub(crate) fn from_parts(
        step_id: String,
        replacements: Vec<(String, ReplacementValue)>,
        origins: Vec<Option<usize>>,
        action: Option<JsonExample>,
        expect_status: Option<u16>,
    ) -> Self {
        Self { step_id, replacements, key_rename: action.map(|action| KeyRenameCase { action, expect_status }), origins }
    }
}

const DERIVE_STREAM: u64 = 0x0de5_17ed_ca5e_0003;
const PARENT_STREAM: u64 = 0x0a2e_17ca_5e00_0003;

pub(crate) fn derive_from_corpus(
    experiment: &Experiment,
    baseline_value: impl Fn(&crate::experiment::types::Step, &str) -> Option<ReplacementValue>,
    corpus: &[FuzzCase],
    seed: u64,
    iteration: u64,
    max_fields: Option<u16>,
) -> Option<FuzzCase> {
    if corpus.is_empty() {
        return None;
    }
    let parent = &corpus[Rng::for_case(seed ^ PARENT_STREAM, iteration).below(corpus.len())];
    derive_case(experiment, baseline_value, parent, seed, iteration, max_fields)
}

pub(crate) fn derive_case(
    experiment: &Experiment,
    baseline_value: impl Fn(&crate::experiment::types::Step, &str) -> Option<ReplacementValue>,
    parent: &FuzzCase,
    seed: u64,
    iteration: u64,
    max_fields: Option<u16>,
) -> Option<FuzzCase> {
    let mut rng = Rng::for_case(seed ^ DERIVE_STREAM, iteration);
    let step = experiment.steps.iter().find(|step| step.id == parent.step_id)?;
    if parent.key_rename.is_some() || parent.replacements.is_empty() {
        return None;
    }
    let descriptors: Vec<(usize, PartDescriptor)> = build_descriptors(experiment)
        .into_iter()
        .enumerate()
        .filter(|(_, descriptor)| descriptor.step_id == parent.step_id && explorable(descriptor))
        .collect();
    let descriptor_of = |selector: &str| descriptors.iter().find(|(_, descriptor)| descriptor.canonical_selector == selector);
    let baseline = collect_baseline_values(experiment, baseline_value, &build_descriptors(experiment));
    let tokens = tokens(experiment);
    let draw = |rng: &mut Rng, (index, descriptor): &(usize, PartDescriptor)| {
        let catalog = enumerate_values_for_descriptor(step, descriptor, None);
        case_value(rng, step, descriptor, &catalog, baseline.get(index), &tokens)
    };
    let mut replacements = parent.replacements.clone();
    let mut origins: Vec<Option<usize>> = if parent.origins.len() == replacements.len() {
        parent.origins.clone()
    } else {
        replacements
            .iter()
            .map(|(selector, _)| descriptor_of(selector).and_then(|(_, descriptor)| descriptor.mutator_index))
            .collect()
    };
    let limit = max_fields.map_or(usize::MAX, |max| usize::from(max).max(1));
    let unused: Vec<&(usize, PartDescriptor)> = descriptors
        .iter()
        .filter(|(_, descriptor)| !replacements.iter().any(|(selector, _)| fields_overlap(selector, &descriptor.canonical_selector)))
        .collect();
    let field = rng.below(replacements.len());
    let operation = rng.below(4);
    let (selector, value) = &replacements[field];
    let text = match value {
        ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text) => Some(text.clone()),
        _ => None,
    };
    let same_field: Vec<&PartDescriptor> = descriptors
        .iter()
        .filter(|(_, descriptor)| &descriptor.canonical_selector == selector)
        .map(|(_, descriptor)| descriptor)
        .collect();
    let text_mode = same_field.iter().copied().find(|descriptor| matches!(descriptor.mutation_mode, Some(ValueMode::Text(_))));
    match (operation, text, descriptor_of(selector)) {
        (0 | 1, Some(text), Some((_, descriptor))) if same_field.iter().all(|descriptor| editable(descriptor)) => {
            let alphabet = derive_alphabet(text_mode.unwrap_or(descriptor), &text);
            let changed = match operation {
                0 => length_step(&mut rng, alphabet, &text),
                _ => small_edit(&mut rng, alphabet, &text),
            };
            let changed = match same_field.iter().filter_map(|descriptor| length_cap(descriptor)).min() {
                Some(cap) => changed.chars().take(cap).collect(),
                None => changed,
            };
            replacements[field].1 = text_like(value, transport_safe(descriptor, changed));
        }
        (3, _, _) if replacements.len() < limit && !unused.is_empty() => {
            let added = unused[rng.below(unused.len())];
            replacements.push((added.1.canonical_selector.clone(), draw(&mut rng, added)));
            origins.push(added.1.mutator_index);
        }
        (_, _, Some(found)) => {
            replacements[field].1 = draw(&mut rng, found);
            origins[field] = found.1.mutator_index;
        }
        (_, _, None) => return None,
    }
    let max_path_chars = experiment.protocols.http.as_ref()
        .map_or(crate::experiment::types::DEFAULT_MAX_PATH_CHARS, |http| http.max_path_chars);
    let replacements = replacements
        .into_iter()
        .map(|(selector, value)| match descriptor_of(&selector) {
            Some((_, descriptor)) => (selector, sendable_path(descriptor, value, max_path_chars)),
            None => (selector, value),
        })
        .collect();
    Some(FuzzCase { step_id: parent.step_id.clone(), replacements, key_rename: parent.key_rename.clone(), origins })
}

fn fields_overlap(first: &str, second: &str) -> bool {
    let contains = |outer: &str, inner: &str| inner.strip_prefix(outer).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
    contains(first, second) || contains(second, first)
}

fn explorable(descriptor: &PartDescriptor) -> bool {
    !matches!(descriptor.mutation_mode, Some(ValueMode::Lines | ValueMode::Values))
}

fn editable(descriptor: &PartDescriptor) -> bool {
    !matches!(descriptor.mutation_mode, Some(ValueMode::Text(generator)) if generator.flips().is_some())
        && !matches!(descriptor.mutation_mode, Some(ValueMode::Absent))
        && descriptor.input_kind != InputKind::Method
}

fn length_cap(descriptor: &PartDescriptor) -> Option<usize> {
    match descriptor.mutation_mode {
        Some(ValueMode::Text(generator)) => generator.max_chars(),
        _ => None,
    }
}

fn derive_alphabet(descriptor: &PartDescriptor, text: &str) -> super::text::Alphabet {
    use super::text::Alphabet;
    if let Some(ValueMode::Text(generator)) = descriptor.mutation_mode {
        return generator.alphabet;
    }
    match text {
        "" => Alphabet::Alphanum,
        text if text.chars().all(|character| character.is_ascii_digit()) => Alphabet::Num,
        text if text.chars().all(|character| character.is_ascii_hexdigit()) => Alphabet::Hex,
        _ => Alphabet::Alphanum,
    }
}

fn length_step(rng: &mut Rng, alphabet: super::text::Alphabet, text: &str) -> String {
    let delta = 1 + rng.below(4);
    let mut characters: Vec<char> = text.chars().collect();
    if characters.is_empty() || rng.below(2) == 0 {
        characters.extend((0..delta).map(|_| alphabet.pick(rng)));
    } else {
        characters.truncate(characters.len().saturating_sub(delta));
    }
    characters.into_iter().collect()
}

fn small_edit(rng: &mut Rng, alphabet: super::text::Alphabet, text: &str) -> String {
    use super::edit::TextEdit;
    let edits: Vec<TextEdit> = (0..1 + rng.below(3))
        .map(|_| {
            let at = rng.below(1 << 30) as u32;
            match rng.below(3) {
                0 => TextEdit::Insert { at, text: alphabet.pick(rng).to_string() },
                1 => TextEdit::Delete { at, len: 1 },
                _ => TextEdit::Replace { at, with: alphabet.pick(rng) },
            }
        })
        .collect();
    super::edit::apply(text, &edits)
}

fn transport_safe(descriptor: &PartDescriptor, text: String) -> String {
    match descriptor.input_kind {
        InputKind::HeaderField => text.chars().filter(|character| super::text::header_safe(*character)).collect(),
        InputKind::EnvVar => text.chars().filter(|character| *character != '\0').collect(),
        _ => text,
    }
}

fn text_like(original: &ReplacementValue, text: String) -> ReplacementValue {
    match original {
        ReplacementValue::HeaderAscii(_) => ReplacementValue::HeaderAscii(text),
        _ => ReplacementValue::JsonString(text),
    }
}

fn sendable_path(descriptor: &PartDescriptor, value: ReplacementValue, max: usize) -> ReplacementValue {
    match value {
        ReplacementValue::JsonString(text)
            if descriptor.input_kind == InputKind::PathField && text.chars().count() > max =>
        {
            ReplacementValue::JsonString(text.chars().take(max).collect())
        }
        other => other,
    }
}

fn generate_v1(
    experiment: &Experiment,
    baseline_value: impl Fn(&crate::experiment::types::Step, &str) -> Option<ReplacementValue>,
    seed: u64,
    iteration: u64,
) -> Option<FuzzCase> {
    let descriptors = build_descriptors(experiment);
    let keys: Vec<_> = experiment.steps.iter()
        .flat_map(|step| step.key_mutators.iter().map(move |key| (step, key)))
        .collect();
    if descriptors.is_empty() && keys.is_empty() {
        return None;
    }
    let mut rng = Rng::for_case(seed, iteration);
    let first = rng.below(descriptors.len() + keys.len());
    if let Some(index) = first.checked_sub(descriptors.len()) {
        let (step, key) = keys[index];
        let destination = loop {
            let length = 4 + rng.below(21);
            let name: String = (0..length).map(|_| key.alphabet.pick(&mut rng)).collect();
            if !key.sibling_names.contains(&name) {
                break name;
            }
        };
        return Some(FuzzCase {
            step_id: step.id.clone(),
            replacements: Vec::new(),
            key_rename: Some(KeyRenameCase {
                action: JsonExample::Rename { key: key.key.clone(), destination },
                expect_status: key.expect_status,
            }),
            origins: Vec::new(),
        });
    }
    let baseline = collect_baseline_values(experiment, baseline_value, &descriptors);
    let tokens = tokens(experiment);
    let step_id = descriptors[first].step_id.clone();
    let same_step: Vec<usize> = (0..descriptors.len())
        .filter(|&index| descriptors[index].step_id == step_id)
        .collect();
    let count = 1 + rng.below(same_step.len().min(MAX_FIELDS_PER_CASE));
    let mut chosen = vec![first];
    while chosen.len() < count {
        let candidate = same_step[rng.below(same_step.len())];
        if !chosen.contains(&candidate) {
            chosen.push(candidate);
        }
    }
    chosen.sort_unstable();

    let step = experiment.steps.iter().find(|step| step.id == step_id)?;
    let replacements = chosen
        .into_iter()
        .map(|index| {
            let descriptor = &descriptors[index];
            let catalog = enumerate_values_for_descriptor(step, descriptor, None);
            let value = case_value(&mut rng, step, descriptor, &catalog, baseline.get(&index), &tokens);
            (descriptor.canonical_selector.clone(), value)
        })
        .collect();
    Some(FuzzCase {
        step_id,
        replacements,
        key_rename: None,
        origins: Vec::new(),
    })
}

fn tokens(experiment: &Experiment) -> Vec<String> {
    TOKENS
        .iter()
        .map(|token| token.to_string())
        .chain(
            build_token_dictionary(experiment)
                .into_iter()
                .map(|token| String::from_utf8_lossy(&token).into_owned()),
        )
        .collect()
}

fn case_value(
    rng: &mut Rng,
    step: &crate::experiment::types::Step,
    descriptor: &PartDescriptor,
    catalog: &[ReplacementValue],
    baseline: Option<&ReplacementValue>,
    tokens: &[String],
) -> ReplacementValue {
    match super::send_time_flips(step, descriptor) {
        Some((alphabet, flips)) => {
            let count = flips.draw(rng);
            ReplacementValue::Edited(super::edit::flips(rng, alphabet, count))
        }
        None => random_value(rng, descriptor, catalog, baseline, tokens),
    }
}

fn random_value(
    rng: &mut Rng,
    descriptor: &PartDescriptor,
    catalog: &[ReplacementValue],
    baseline: Option<&ReplacementValue>,
    tokens: &[String],
) -> ReplacementValue {
    let header = descriptor.input_kind == InputKind::HeaderField;
    let text_value = |text: String| {
        if header {
            ReplacementValue::HeaderAscii(text)
        } else {
            ReplacementValue::JsonString(text)
        }
    };
    if descriptor.input_kind == InputKind::Method {
        return match catalog {
            [] => baseline.cloned().unwrap_or_else(|| ReplacementValue::JsonString("GET".into())),
            choices => choices[rng.below(choices.len())].clone(),
        };
    }
    if descriptor.mutation_mode == Some(ValueMode::Absent) {
        return ReplacementValue::Absent;
    }
    if let Some(ValueMode::Text(generator)) = descriptor.mutation_mode {
        let baseline_text = match baseline {
            Some(ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text)) => Some(text.as_str()),
            _ => None,
        };
        return text_value(generator.generate(rng, "", baseline_text));
    }
    let textual = descriptor.input_kind != InputKind::JsonField;
    let texts: Vec<&str> = catalog
        .iter()
        .chain(baseline)
        .filter_map(|value| match value {
            ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    let start = |rng: &mut Rng| -> String {
        match baseline {
            Some(ReplacementValue::JsonString(text)) if rng.chance(50) => text.clone(),
            _ => rng.pick(&texts).map_or_else(|| "nadir".to_string(), |text| text.to_string()),
        }
    };

    let choice = rng.below(if textual { 3 } else { 4 });
    let text = match choice {
        0 if !catalog.is_empty() => return catalog[rng.below(catalog.len())].clone(),
        2 => {
            let joined = format!("{}{}", start(rng), start(rng));
            mutate_text(rng, joined, tokens)
        }
        3 => return ReplacementValue::JsonValue(random_json(rng, 2)),
        _ => {
            let text = start(rng);
            mutate_text(rng, text, tokens)
        }
    };
    if header {
        text_value(text.chars().filter(|character| crate::mutation::text::header_safe(*character)).collect())
    } else {
        text_value(text)
    }
}

fn mutate_text(rng: &mut Rng, text: String, tokens: &[String]) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    for _ in 0..1 + rng.below(4) {
        let position = rng.below(chars.len() + 1);
        match rng.below(6) {
            0 => {
                let token = &tokens[rng.below(tokens.len())];
                chars.splice(position..position, token.chars());
            }
            1 if !chars.is_empty() => {
                let end = (position + 1 + rng.below(8)).min(chars.len());
                chars.drain(position.min(end)..end);
            }
            2 if !chars.is_empty() => {
                let end = (position + 1 + rng.below(16)).min(chars.len());
                let piece: Vec<char> = chars[position.min(end)..end].to_vec();
                for _ in 0..1 + rng.below(8) {
                    chars.splice(end..end, piece.iter().copied());
                }
            }
            3 if !chars.is_empty() => {
                let index = rng.below(chars.len());
                chars[index] = CHARACTERS[rng.below(CHARACTERS.len())];
            }
            4 if !chars.is_empty() => {
                let copy = chars.clone();
                for _ in 0..1 + rng.below(50) {
                    chars.extend_from_slice(&copy);
                }
            }
            5 => chars.truncate(position),
            _ => chars.insert(position, CHARACTERS[rng.below(CHARACTERS.len())]),
        }
        chars.truncate(MAX_TEXT_LENGTH);
    }
    chars.into_iter().collect()
}

fn random_json(rng: &mut Rng, depth: u32) -> Value {
    let kinds = if depth == 0 { 5 } else { 7 };
    match rng.below(kinds) {
        0 => Value::Null,
        1 => Value::Bool(rng.chance(50)),
        2 => {
            const INTEGERS: [i64; 8] =
                [0, -1, 1, 2_147_483_648, -2_147_483_649, 9_007_199_254_740_993, i64::MAX, i64::MIN];
            Value::from(INTEGERS[rng.below(INTEGERS.len())])
        }
        3 => {
            const FLOATS: [f64; 5] = [0.1, -0.0, 1e308, -1e308, 5e-324];
            Value::from(FLOATS[rng.below(FLOATS.len())])
        }
        4 => Value::from("A".repeat(1 + rng.below(10_000))),
        5 => Value::Array(
            (0..rng.below(4))
                .map(|_| random_json(rng, depth - 1))
                .collect(),
        ),
        _ => Value::Object(
            (0..rng.below(4))
                .map(|index| (format!("nadir{index}"), random_json(rng, depth - 1)))
                .collect(),
        ),
    }
}

pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn for_case(seed: u64, iteration: u64) -> Self {
        let mut rng = Self(seed ^ iteration.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        rng.next();
        rng
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        (!items.is_empty()).then(|| &items[self.below(items.len())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generated_values_digest(modes: Vec<(InputKind, ValueMode)>) -> String {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        for (kind, mode) in modes {
            let descriptor = PartDescriptor {
                step_id: "s".into(),
                canonical_selector: "x".into(),
                input_kind: kind,
                representation: crate::mutation::ValueRepresentation::JsonString,
                mutation_mode: Some(mode),
                mutator_index: None,
            };
            for baseline in [None, Some(ReplacementValue::JsonString("hello world".into()))] {
                for iteration in 0..64 {
                    let mut rng = Rng::for_case(7, iteration);
                    let value = random_value(&mut rng, &descriptor, &[], baseline.as_ref(), &[]);
                    hasher.update(format!("{value:?}\n").as_bytes());
                }
            }
        }
        hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn generated_values_stay_stable_for_replay() {
        use crate::mutation::text::{TextGenerator, TextLength};
        let near = ValueMode::Text(TextGenerator { alphabet: Alphabet::Alphanum, length: TextLength::NearBaseline });
        let short = |alphabet| ValueMode::Text(TextGenerator { alphabet, length: TextLength::Short });
        let bounds = |alphabet| ValueMode::Text(TextGenerator::bounded(alphabet, 3, 5, 12));
        let cases = [
            ("alphanum near baseline", vec![(InputKind::JsonField, near), (InputKind::HeaderField, near)], "b63bf0c5f5719bbbcbbdf6626137f9dde17298c5d6826d5b5f7bb2bfa29dbced"),
            ("envar short", vec![
                (InputKind::EnvVar, short(Alphabet::Alpha)),
                (InputKind::EnvVar, short(Alphabet::Alphanum)),
                (InputKind::EnvVar, short(Alphabet::Num)),
                (InputKind::EnvVar, short(Alphabet::EnvRaw)),
            ], "03a121b64679f33aa7f27cbcd5c9cbddaa5e007ed0b7785904e2c7fc46dedfbe"),
            ("bounds", vec![
                (InputKind::JsonField, bounds(Alphabet::Alpha)),
                (InputKind::JsonField, bounds(Alphabet::Raw)),
                (InputKind::HeaderField, bounds(Alphabet::HeaderRaw)),
                (InputKind::EnvVar, bounds(Alphabet::EnvRaw)),
                (InputKind::JsonField, bounds(Alphabet::Num)),
            ], "9e9661ea70084d23bfa910a8597c156c37002dfb7cdb9a9562f9e177f63bea62"),
        ];
        for (name, modes, expected) in cases {
            assert_eq!(generated_values_digest(modes), expected, "{name}");
        }
    }

    #[test]
    fn random_path_values_are_cut_to_a_sendable_length() {
        let descriptor = |input_kind| PartDescriptor {
            step_id: "s".into(),
            canonical_selector: "path.id".into(),
            input_kind,
            representation: crate::mutation::ValueRepresentation::JsonString,
            mutation_mode: None,
            mutator_index: None,
        };
        let long = ReplacementValue::JsonString("é".repeat(5000));
        match sendable_path(&descriptor(InputKind::PathField), long.clone(), 4096) {
            ReplacementValue::JsonString(text) => assert_eq!(text.chars().count(), 4096),
            other => panic!("{other:?}"),
        }
        match sendable_path(&descriptor(InputKind::PathField), long.clone(), 10) {
            ReplacementValue::JsonString(text) => assert_eq!(text, "é".repeat(10)),
            other => panic!("{other:?}"),
        }
        assert_eq!(sendable_path(&descriptor(InputKind::HeaderField), long.clone(), 10), long);
    }
    use crate::adapters::http::contract;
    use crate::experiment::types::ExplorationStrategy;
    use crate::{config, experiment};
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn three_parts(max_fields: &str) -> Experiment {
        let directory = std::env::temp_dir().join(format!("nadir-parts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("openapi.yaml"), r#"
openapi: 3.1.0
info: {title: t, version: "1"}
paths:
  /items:
    post:
      operationId: postItem
      requestBody:
        content:
          application/json:
            schema: {type: object, properties: {a: {type: string}, b: {type: string}}}
            example: {a: x, b: y}
      responses: {"200": {description: OK}}
"#).unwrap();
        std::fs::write(directory.join("experiment.yaml"), format!(r#"
version: 1
experiment:
  name: parts
  max_cases: 10
  exploration: {{strategy: fuzz, duration_s: 1, seed: 1{max_fields}}}
  adapters:
    http: {{base_url: "http://127.0.0.1:9", openapi: ./openapi.yaml}}
  steps:
    - id: item
      adapter: http
      operation_id: postItem
      cases:
        mutators:
          - {{use: json, fields: [a], mode: edge_cases}}
          - {{use: json, fields: [a, b], mode: unconstrained}}
          - {{use: http, fields: [header.X-K], mode: absent}}
          - {{use: http, fields: [header.X-K], mode: values, values: [kept]}}
"#)).unwrap();
        let resolved = config::load_resolved(&directory.join("experiment.yaml")).unwrap();
        let _ = std::fs::remove_dir_all(&directory);
        (*resolved.experiment).clone()
    }

    #[test]
    fn v2_chooses_how_many_parts_then_which_ones_then_the_mutator() {
        let experiment = three_parts("");
        let runs = 3000;
        let (mut by_count, mut by_part, mut absent) = ([0usize; 4], [0usize; 3], 0usize);
        let v2 = |iteration| generate_case_with(&experiment, |_, _| None, 11, iteration, GeneratorVersion::V2, None);
        for iteration in 0..runs {
            let case = v2(iteration).unwrap();
            assert_eq!(case, v2(iteration).unwrap());
            assert!(case.origins.is_empty());
            let selectors: Vec<&str> = case.replacements.iter().map(|(selector, _)| selector.as_str()).collect();
            let mut unique = selectors.clone();
            unique.dedup();
            assert_eq!(unique, selectors, "a part changed twice: {selectors:?}");
            by_count[selectors.len()] += 1;
            for (index, part) in ["body.a", "body.b", "header.X-K"].iter().enumerate() {
                if selectors.contains(part) {
                    by_part[index] += 1;
                }
            }
            absent += case.replacements.iter()
                .filter(|(selector, value)| selector == "header.X-K" && *value == ReplacementValue::Absent)
                .count();
        }
        let share = |count: usize, total: usize| count as f64 / total as f64;
        for count in 1..=3 {
            assert!((share(by_count[count], runs as usize) - 1.0 / 3.0).abs() < 0.05, "{by_count:?}");
        }
        for part in by_part {
            assert!((share(part, runs as usize) - 2.0 / 3.0).abs() < 0.05, "{by_part:?}");
        }
        assert!((share(absent, by_part[2]) - 0.5).abs() < 0.06, "{absent} of {}", by_part[2]);
    }

    #[test]
    fn v3_leaves_exact_lists_out_and_records_where_each_change_came_from() {
        let experiment = three_parts("");
        for iteration in 0..500 {
            let case = generate_case(&experiment, None, 11, iteration).unwrap();
            assert_eq!(case.origins.len(), case.replacements.len());
            for ((selector, value), origin) in case.replacements.iter().zip(&case.origins) {
                match selector.as_str() {
                    "body.a" => assert!(matches!(origin, Some(0 | 1)), "{origin:?}"),
                    "body.b" => assert_eq!(*origin, Some(1)),
                    "header.X-K" => {
                        assert_eq!(*origin, Some(2));
                        assert_eq!(*value, ReplacementValue::Absent);
                    }
                    other => panic!("unexpected part {other}"),
                }
            }
        }
        let (experiment, contract) = load("create-record");
        for iteration in 0..200 {
            let case = generate_case(&experiment, Some(&contract), 7, iteration).unwrap();
            assert_ne!(case.step_id, "get_template", "a header with only a value list is not explored");
        }
    }

    #[test]
    fn max_fields_caps_the_parts_of_a_case() {
        let experiment = three_parts(", max_fields: 1");
        let ExplorationStrategy::Fuzz { max_fields, .. } = experiment.exploration.strategy else {
            panic!("fuzz strategy expected");
        };
        assert_eq!(max_fields, Some(1));
        for iteration in 0..200 {
            let case = generate_case_with(&experiment, |_, _| None, 3, iteration, GeneratorVersion::V2, max_fields)
                .unwrap();
            assert_eq!(case.replacements.len(), 1);
        }
    }

    #[test]
    fn saved_cases_without_a_generator_use_the_first_rule() {
        let old: crate::artifacts::FuzzCaseRef =
            serde_json::from_value(serde_json::json!({"seed": 7, "iteration": 3})).unwrap();
        assert_eq!((old.generator, old.max_fields), (1, None));
        assert_eq!(GeneratorVersion::from_number(old.generator), Some(GeneratorVersion::V1));
        let new = crate::artifacts::FuzzCaseRef { seed: 7, iteration: 3, generator: 2, max_fields: None, case: None };
        assert_eq!(serde_json::to_value(new).unwrap(), serde_json::json!({"seed": 7, "iteration": 3, "generator": 2}));
        assert_eq!(GeneratorVersion::from_number(3), Some(GeneratorVersion::Derived));
        assert_eq!(GeneratorVersion::from_number(4), Some(GeneratorVersion::V3));
        assert_eq!(GeneratorVersion::from_number(5), None);
    }

    #[test]
    fn v1_cases_are_unchanged() {
        use sha2::{Digest, Sha256};
        for (name, expected) in [
            ("create-record", "67ea2063aab1e8e5b48f11ad8d0c27de42530b5c7aa341a245da26f878542374"),
            ("fuzz-probe", "41de68eaafa8bac30a3124b5d8407d45fa63825fea71e1ae94e2d41f551543fd"),
        ] {
            let (experiment, contract) = load(name);
            let text: String = (0..40)
                .map(|iteration| {
                    let case = generate_case_with(&experiment, |step, selector| {
                        crate::adapters::http::execution::baseline_value(&contract, step, selector)
                    }, 7, iteration, GeneratorVersion::V1, None);
                    format!("{}\n", legacy_debug(case.as_ref()))
                })
                .collect();
            assert_eq!(format!("{:x}", Sha256::digest(text.as_bytes())), expected, "{name}");
        }
    }

    fn legacy_debug(case: Option<&FuzzCase>) -> String {
        match case {
            Some(case) => format!(
                "Some(FuzzCase {{ step_id: {:?}, replacements: {:?}, key_rename: {:?} }})",
                case.step_id, case.replacements, case.key_rename
            ),
            None => "None".into(),
        }
    }

    fn load(name: &str) -> (Experiment, ResolvedContract) {
        let examples = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples");
        let raw = config::load(&examples.join(format!("{name}/experiment.yaml"))).unwrap();
        let contract =
            contract::load_contract(&examples.join("create-record/openapi.yaml")).unwrap();
        let contracts: HashMap<_, _> = [
            ("./openapi.yaml".to_string(), contract.clone()),
            ("../create-record/openapi.yaml".to_string(), contract.clone()),
        ]
        .into_iter()
        .collect();
        (experiment::resolve_experiment(raw, &contracts, &examples).unwrap(), contract)
    }

    #[test]
    fn derived_cases_are_reproducible_change_their_parent_and_respect_max_fields() {
        let (experiment, contract) = load("create-record");
        let baseline = |step: &crate::experiment::types::Step, selector: &str| {
            crate::adapters::http::execution::baseline_value(&contract, step, selector)
        };
        let parent = generate_case(&experiment, Some(&contract), 42, 0).unwrap();
        let derived: Vec<FuzzCase> = (0..40).filter_map(|iteration| derive_case(&experiment, baseline, &parent, 42, iteration, None)).collect();
        assert_eq!(derived.len(), 40);
        assert!(derived.iter().filter(|case| **case != parent).count() >= 30);
        for (iteration, case) in derived.iter().enumerate() {
            assert_eq!(Some(case), derive_case(&experiment, baseline, &parent, 42, iteration as u64, None).as_ref());
            let saved: FuzzCase = serde_json::from_value(serde_json::to_value(case).unwrap()).unwrap();
            assert_eq!(&saved, case);
        }
        let single = FuzzCase { replacements: parent.replacements[..1].to_vec(), origins: parent.origins.iter().take(1).copied().collect(), ..parent.clone() };
        for iteration in 0..40 {
            let case = derive_case(&experiment, baseline, &single, 42, iteration, Some(1)).unwrap();
            assert_eq!(case.replacements.len(), 1, "iteration {iteration}");
        }
        assert_eq!(derive_from_corpus(&experiment, baseline, &[], 42, 1, None), None);
    }

    #[test]
    fn derivation_never_combines_a_list_with_a_field_inside_it() {
        assert!(fields_overlap("body.items", "body.items.*.plaintext"));
        assert!(fields_overlap("body.items.*.plaintext", "body.items"));
        assert!(fields_overlap("body.items", "body.items"));
        assert!(!fields_overlap("body.items", "body.items_count"));
        assert!(!fields_overlap("body.profile", "body.items.*.plaintext"));
    }

    #[test]
    fn derivation_steps_lengths_within_the_policy_and_keeps_flips_as_flips() {
        use crate::mutation::text::{Alphabet, FlipCount, TextGenerator, TextLength};
        let mut rng = Rng::for_case(9, 9);
        for _ in 0..50 {
            let changed = length_step(&mut rng, Alphabet::Num, "411111111111111");
            let delta = changed.chars().count().abs_diff(15);
            assert!((1..=4).contains(&delta), "{changed}");
            assert!(changed.chars().all(|character| character.is_ascii_digit()), "{changed}");
        }
        let descriptor = |length| PartDescriptor {
            step_id: "s".into(),
            canonical_selector: "body.x".into(),
            input_kind: InputKind::JsonField,
            representation: crate::mutation::ValueRepresentation::JsonString,
            mutation_mode: Some(ValueMode::Text(TextGenerator { alphabet: Alphabet::Num, length })),
            mutator_index: None,
        };
        let bounded = descriptor(TextLength::Bounds { below: 0, above: 17, max: 40 });
        assert!(editable(&bounded));
        assert_eq!(length_cap(&bounded), Some(40));
        let flips = descriptor(TextLength::Flips(FlipCount { min: 1, max: 2, each: None }));
        assert!(!editable(&flips));
        assert_eq!(derive_alphabet(&PartDescriptor { mutation_mode: None, ..bounded.clone() }, "abc123"), Alphabet::Hex);
    }

    #[test]
    fn cases_are_reproducible_from_seed_and_iteration() {
        let (experiment, contract) = load("create-record");
        for iteration in 0..200 {
            let first = generate_case(&experiment, Some(&contract), 42, iteration).unwrap();
            let again = generate_case(&experiment, Some(&contract), 42, iteration).unwrap();
            assert_eq!(first, again, "iteration {iteration}");
            assert!(!first.replacements.is_empty());
            assert!(first.replacements.len() <= MAX_FIELDS_PER_CASE);
        }
        let differs = (0..50).any(|iteration| {
            generate_case(&experiment, Some(&contract), 42, iteration)
                != generate_case(&experiment, Some(&contract), 43, iteration)
        });
        assert!(differs, "different seeds should give different cases");
    }

    #[test]
    fn cases_stay_within_one_step_and_send_valid_headers() {
        let (experiment, contract) = load("create-record");
        let mut steps = std::collections::BTreeSet::new();
        let mut kinds = std::collections::BTreeSet::new();
        for iteration in 0..500 {
            let case = generate_case_with(&experiment, |step, selector| {
                crate::adapters::http::execution::baseline_value(&contract, step, selector)
            }, 7, iteration, GeneratorVersion::V2, None).unwrap();
            steps.insert(case.step_id.clone());
            for (selector, value) in &case.replacements {
                let step = experiment.steps.iter().find(|step| step.id == case.step_id).unwrap();
                assert!(
                    step.mutators.iter().any(|mutator| match mutator {
                        crate::experiment::types::MutatorDecl::Json { fields, .. } => fields
                            .iter()
                            .flatten()
                            .any(|field| selector == &format!("body.{field}")),
                        crate::experiment::types::MutatorDecl::Http { fields, .. } => fields
                            .iter()
                            .any(|field| selector == &field.selector()),
                        crate::experiment::types::MutatorDecl::Envar { .. } => false,
                        crate::experiment::types::MutatorDecl::Malform { .. } | crate::experiment::types::MutatorDecl::EnvFile { .. } | crate::experiment::types::MutatorDecl::Body { .. } => false,
                    }),
                    "{selector} is not mutable in {}",
                    case.step_id
                );
                match value {
                    ReplacementValue::HeaderAscii(text) => {
                        assert!(http::HeaderValue::from_str(text).is_ok(), "{text:?}")
                    }
                    ReplacementValue::JsonString(text) => {
                        assert!(text.chars().count() <= MAX_TEXT_LENGTH);
                        kinds.insert("string");
                    }
                    ReplacementValue::JsonValue(_) => {
                        kinds.insert("json");
                    }
                    ReplacementValue::Absent => {
                        kinds.insert("absent");
                    }
                    ReplacementValue::Edited(_) => {
                        kinds.insert("edited");
                    }
                }
            }
        }
        assert_eq!(steps.len(), 2, "both mutable steps should be fuzzed: {steps:?}");
        assert!(kinds.contains("string") && kinds.contains("json"), "{kinds:?}");
    }

    #[test]
    fn no_mutable_fields_means_no_cases() {
        let (mut experiment, contract) = load("create-record");
        for step in &mut experiment.steps {
            step.mutators.clear();
        }
        assert_eq!(generate_case(&experiment, Some(&contract), 1, 0), None);
    }

    #[test]
    fn alphanumeric_mutations_generate_only_strings_of_varied_lengths() {
        let (mut experiment, contract) = load("create-record");
        for step in &mut experiment.steps {
            if step.id != "post_record" {
                step.mutators.clear();
                continue;
            }
            let [crate::experiment::types::MutatorDecl::Json { mode, .. }] =
                step.mutators.as_mut_slice()
            else {
                panic!("expected one JSON mutator");
            };
            *mode = ValueMode::Text(crate::mutation::text::TextGenerator { alphabet: Alphabet::Alphanum, length: crate::mutation::text::TextLength::NearBaseline });
        }

        let mut lengths = std::collections::BTreeSet::new();
        for iteration in 0..100 {
            let case = generate_case(&experiment, Some(&contract), 1, iteration).unwrap();
            assert_eq!(case.step_id, "post_record");
            let [(selector, ReplacementValue::JsonString(text))] = case.replacements.as_slice()
            else {
                panic!("expected one string replacement");
            };
            assert_eq!(selector, "body.title");
            assert!(text.bytes().all(|byte| byte.is_ascii_alphanumeric()));
            assert!(text.len() <= 256);
            lengths.insert(text.len());
        }
        assert!(lengths.contains(&0));
        assert!(lengths.contains(&256));
        assert!(lengths.len() > 2);
    }
}
