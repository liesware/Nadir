use std::collections::BTreeMap;

use serde_json::Value;

use crate::experiment::types::{parse_file_selector, JsonExample, MutatorDecl, ReplacementValue, Step};

#[derive(Debug)]
pub(crate) struct FileChange {
    pub file: String,
    pub contents: Vec<u8>,
    pub notes: Vec<String>,
}

pub(crate) fn is_file_selector(selector: &str) -> bool {
    parse_file_selector(selector).is_some()
}

pub(crate) fn changes(
    step: &Step,
    replacements: &[(String, ReplacementValue)],
    example: Option<&JsonExample>,
) -> Result<Vec<FileChange>, String> {
    let mut edited: BTreeMap<&str, (Value, Vec<String>)> = BTreeMap::new();
    let mut fields: Vec<(&str, &str, &ReplacementValue)> = replacements
        .iter()
        .filter_map(|(selector, replacement)| {
            parse_file_selector(selector).map(|(file, field)| (file, field, replacement))
        })
        .collect();
    fields.sort_by(|(_, left, _), (_, right, _)| path_order(right).cmp(&path_order(left)));
    for (file, field, replacement) in fields {
        let base = json_file(step, file).ok_or_else(|| format!("{file} is not a json file of step '{}'", step.id))?;
        let (value, notes) = edited.entry(file).or_insert_with(|| (base.clone(), Vec::new()));
        let old = crate::formats::json::get_indexed(value, field).map_or("(absent)".to_owned(), short);
        let new = match replacement {
            ReplacementValue::JsonString(text) | ReplacementValue::HeaderAscii(text) => Some(Value::String(text.clone())),
            ReplacementValue::JsonValue(value) => Some(value.clone()),
            ReplacementValue::Absent => None,
        };
        notes.push(match &new {
            Some(new) => format!("{field} = {}   (was: {old})", short(new)),
            None => format!("{field} removed   (was: {old})"),
        });
        if !crate::formats::json::replace_indexed(value, field, new) {
            let note = notes.pop().unwrap_or_default();
            notes.push(format!("{note}   (skipped: its parent changed)"));
        }
    }
    let mut changes: Vec<FileChange> = edited
        .into_iter()
        .map(|(file, (value, notes))| {
            let mut contents = serde_json::to_vec_pretty(&value).map_err(|error| format!("{file}: {error}"))?;
            contents.push(b'\n');
            Ok(FileChange { file: file.to_owned(), contents, notes })
        })
        .collect::<Result<_, String>>()?;
    if let Some(JsonExample::Edits { edits }) = example {
        let (file, base) = step
            .mutators
            .iter()
            .find_map(|mutator| match mutator {
                MutatorDecl::Body { file: Some(file), .. } => Some((&file.file, &file.base)),
                _ => None,
            })
            .ok_or_else(|| format!("step '{}' has no use: body file to edit", step.id))?;
        changes.push(FileChange {
            file: file.clone(),
            contents: crate::mutation::body::apply(base, edits).into_bytes(),
            notes: vec![format!("{} random edits", edits.len())],
        });
    }
    Ok(changes)
}

pub(crate) fn case_expectations<'a>(
    step: &'a Step,
    step_id: &str,
    plan: &crate::evaluation::case::ExecutedPlan,
) -> (bool, Vec<&'a crate::experiment::types::FileExpect>) {
    use crate::evaluation::case::ExecutedPlan;
    let (selectors, body_edits): (Vec<&str>, bool) = match plan {
        ExecutedPlan::Variant { step_id: case_step, selector, .. } if case_step == step_id => {
            (vec![selector.as_str()], false)
        }
        ExecutedPlan::Fuzz { step_id: case_step, replacements, body_edits, .. } if case_step == step_id => {
            (replacements.iter().map(|(selector, _)| selector.as_str()).collect(), *body_edits)
        }
        _ => return (false, Vec::new()),
    };
    let fields: Vec<(&str, &str)> = selectors.into_iter().filter_map(parse_file_selector).collect();
    let mut expectations = Vec::new();
    for mutator in &step.mutators {
        let expect = match mutator {
            MutatorDecl::Json { fields: listed, file: Some(json), .. } => json.expect.as_ref().filter(|_| {
                fields.iter().any(|(file, field)| {
                    *file == json.file && listed.iter().flatten().any(|candidate| candidate == field)
                })
            }),
            MutatorDecl::Body { file: Some(body), .. } => body.expect.as_ref().filter(|_| body_edits),
            _ => None,
        };
        if let Some(expect) = expect.filter(|expect| !expectations.contains(expect)) {
            expectations.push(expect);
        }
    }
    (!fields.is_empty() || body_edits, expectations)
}

pub(crate) fn baseline_value(step: &Step, selector: &str) -> Option<ReplacementValue> {
    let (file, field) = parse_file_selector(selector)?;
    Some(match crate::formats::json::get_indexed(json_file(step, file)?, field)? {
        Value::String(text) => ReplacementValue::JsonString(text.clone()),
        other => ReplacementValue::JsonValue(other.clone()),
    })
}

pub(crate) fn template_lines(step: &Step) -> Vec<String> {
    let mut lines = Vec::new();
    for mutator in &step.mutators {
        match mutator {
            MutatorDecl::Json { fields, mode, values, lines: value_lines, file: Some(file), .. } => {
                let fields = fields.as_deref().unwrap_or_default();
                let target = match fields {
                    [only] => only.clone(),
                    many => format!("{{{}}}", many.join(", ")),
                };
                let mut details = Vec::new();
                if fields.len() > 1 {
                    details.push("one field per case".to_owned());
                }
                if let Some((below, _, max)) = crate::adapters::http::template::text_bounds(mode) {
                    details.push(format!("length ~{below}, max {max}"));
                }
                if let Some(count) = crate::adapters::http::template::text_flips(mode) {
                    details.push(format!("{} of the original", crate::mutation::text::flips_description(count)));
                }
                if let Some(value_lines) = value_lines {
                    details.push(format!("{} lines from {}", value_lines.lines.len(), value_lines.path));
                }
                if !values.is_empty() {
                    details.push(format!("plus {} custom values", values.len()));
                }
                let details = if details.is_empty() { String::new() } else { format!("   ({})", details.join(", ")) };
                lines.push(format!("{}: {target}={{{{{}}}}}{details}", file.file, crate::adapters::http::template::mode_name(mode)));
            }
            MutatorDecl::Body { alphabet, plan, file: Some(file) } => {
                let details = match plan {
                    crate::mutation::body::EditPlan::Mixed { max } => format!("random edits, 1 to {max} per case"),
                    crate::mutation::body::EditPlan::Flips(count) => format!("{} per case", crate::mutation::text::flips_description(*count)),
                };
                lines.push(format!("{}: {{{{body {}}}}}   ({details})", file.file, alphabet.name()));
            }
            _ => {}
        }
    }
    lines
}

fn path_order(field: &str) -> (usize, Vec<(Option<usize>, &str)>) {
    let segments = field.split('.').map(|segment| (segment.parse::<usize>().ok(), segment)).collect::<Vec<_>>();
    (segments.len(), segments)
}

fn json_file<'a>(step: &'a Step, file: &str) -> Option<&'a Value> {
    step.mutators.iter().find_map(|mutator| match mutator {
        MutatorDecl::Json { file: Some(json), .. } if json.file == file => Some(&json.base),
        _ => None,
    })
}

fn short(value: &Value) -> String {
    let text = value.to_string();
    let count = text.chars().count();
    if count <= 120 {
        text
    } else {
        format!("{}… ({count} characters)", text.chars().take(120).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experiment::types::{JsonFile, ValueMode};

    fn step(base: Value) -> Step {
        Step {
            id: "app".into(),
            protocol: crate::experiment::types::ProtocolKind::Cli,
            format: crate::formats::PayloadFormat::Json,
            operation_key: String::new(),
            body_example: None,
            bindings: Vec::new(),
            auth: None,
            outputs: Vec::new(),
            mutators: vec![MutatorDecl::Json {
                fields: Some(vec!["limit".into(), "items.0".into()]),
                mode: ValueMode::EdgeCases,
                values: Vec::new(),
                field_schemas: Default::default(),
                lines: None,
                file: Some(JsonFile { file: "config.json".into(), base, sha256: String::new(), expect: None }),
            }],
            corpora: Vec::new(),
            key_mutators: Vec::new(),
            oracles: Vec::new(),
            examples: Vec::new(),
            declared_statuses: Vec::new(),
            print: false,
            debug: None,
            command: None,
            env_config: None,
            cli: None,
        }
    }

    #[test]
    fn changes_rewrite_only_the_touched_fields() {
        let step = step(serde_json::json!({"limit": 5, "items": ["a", "b"], "name": "x"}));
        let none = changes(&step, &[], None).unwrap();
        assert!(none.is_empty(), "an untouched file keeps its copied bytes");
        let replaced = changes(
            &step,
            &[
                ("file:config.json:limit".into(), ReplacementValue::JsonValue(Value::from(-1))),
                ("file:config.json:items.0".into(), ReplacementValue::Absent),
            ],
            None,
        )
        .unwrap();
        let [change] = replaced.as_slice() else { panic!("{replaced:?}") };
        assert_eq!(change.file, "config.json");
        let written: Value = serde_json::from_slice(&change.contents).unwrap();
        assert_eq!(written, serde_json::json!({"limit": -1, "items": ["b"], "name": "x"}));
        assert_eq!(change.notes, ["items.0 removed   (was: \"a\")", "limit = -1   (was: 5)"]);
        assert_eq!(
            baseline_value(&step, "file:config.json:items.1"),
            Some(ReplacementValue::JsonString("b".into()))
        );
    }

    #[test]
    fn an_outer_change_wins_over_one_inside_it() {
        let mut step = step(serde_json::json!({"hash": {"alg": "SHA-256"}, "items": [1, 2, 3]}));
        let MutatorDecl::Json { fields, .. } = &mut step.mutators[0] else { unreachable!() };
        *fields = Some(vec!["hash".into(), "hash.alg".into(), "items.0".into(), "items.2".into()]);
        let replaced = changes(
            &step,
            &[
                ("file:config.json:hash".into(), ReplacementValue::JsonString("x".into())),
                ("file:config.json:hash.alg".into(), ReplacementValue::JsonValue(Value::Null)),
                ("file:config.json:items.0".into(), ReplacementValue::Absent),
                ("file:config.json:items.2".into(), ReplacementValue::Absent),
            ],
            None,
        )
        .unwrap();
        let written: Value = serde_json::from_slice(&replaced[0].contents).unwrap();
        assert_eq!(written, serde_json::json!({"hash": "x", "items": [2]}));
    }

    #[test]
    fn body_edits_change_the_original_text() {
        let mut step = step(Value::Null);
        step.mutators = vec![MutatorDecl::Body {
            alphabet: crate::mutation::text::Alphabet::Alpha,
            plan: crate::mutation::body::EditPlan::Mixed { max: 1 },
            file: Some(crate::experiment::types::BodyFile { file: "a.json".into(), base: "{ \"k\": 1 }".into(), expect: None }),
        }];
        let edits = vec![crate::mutation::body::BodyEdit::Delete { at: 0, len: 2 }];
        let written = changes(&step, &[], Some(&JsonExample::Edits { edits })).unwrap();
        assert_eq!(written[0].contents, b"\"k\": 1 }");
        assert_eq!(written[0].notes, ["1 random edits"]);
    }
}
