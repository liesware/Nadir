use crate::experiment::types::{parse_file_selector, JsonExample, MutatorDecl, MutatorExpect, Step};

use super::case::ExecutedPlan;

pub(crate) struct CaseExpectations<'a> {
    pub file_changed: bool,
    pub expectations: Vec<&'a MutatorExpect>,
}

pub(crate) fn case_expectations<'a>(step: &'a Step, plan: &ExecutedPlan) -> CaseExpectations<'a> {
    let none = CaseExpectations { file_changed: false, expectations: Vec::new() };
    let (selectors, origins, body_edits): (Vec<&str>, Option<Vec<usize>>, bool) = match plan {
        ExecutedPlan::Variant { step_id, selector, replay, .. } if step_id == &step.id => (
            vec![selector.as_str()],
            replay.as_ref().and_then(|variant| variant.mutator).map(|mutator| vec![mutator]),
            false,
        ),
        ExecutedPlan::BodyCase { step_id, .. } if step_id == &step.id => (Vec::new(), None, true),
        ExecutedPlan::Fuzz { step_id, replacements, origins, json_example, .. } if step_id == &step.id => (
            replacements.iter().map(|(selector, _)| selector.as_str()).collect(),
            (origins.len() == replacements.len() && !origins.is_empty())
                .then(|| origins.iter().copied().collect::<Option<Vec<usize>>>())
                .flatten(),
            matches!(json_example, Some(JsonExample::Edits { .. })),
        ),
        _ => return none,
    };
    let file_fields: Vec<(&str, &str)> = selectors.iter().filter_map(|selector| parse_file_selector(selector)).collect();
    let mut expectations = Vec::new();
    for (index, mutator) in step.mutators.iter().enumerate() {
        let Some(expect) = mutator.expect() else { continue };
        let judged = match (&origins, mutator) {
            (_, MutatorDecl::Body { .. }) => body_edits,
            (Some(origins), _) => origins.contains(&index),
            (None, MutatorDecl::Json { fields: listed, file: Some(json), .. }) => file_fields.iter().any(|(file, field)| {
                *file == json.file && listed.iter().flatten().any(|candidate| candidate == field)
            }),
            (None, MutatorDecl::Json { fields: listed, file: None, .. }) => selectors.iter().any(|selector| {
                selector
                    .strip_prefix("body.")
                    .is_some_and(|field| listed.iter().flatten().any(|candidate| candidate == field))
            }),
            (None, MutatorDecl::Http { fields, .. }) => selectors.iter().any(|selector| {
                fields.iter().any(|field| field.selector().eq_ignore_ascii_case(selector))
            }),
            (None, _) => false,
        };
        if judged && !expectations.contains(&expect) {
            expectations.push(expect);
        }
    }
    let file_changed = step.protocol.definition().runs_processes && (!file_fields.is_empty() || body_edits);
    CaseExpectations { file_changed, expectations }
}
