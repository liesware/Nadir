use crate::evaluation::case::ExecutedPlan;
use crate::experiment::types::{
    envar_replacement, Experiment, JsonExample, ReplacementValue, Step, FILE_SELECTOR_PREFIX,
};
use crate::inspect;

pub(crate) fn describe(
    experiment: &Experiment,
    plan: &ExecutedPlan,
    baseline: impl Fn(&Step, &str) -> Option<ReplacementValue>,
    hidden: &[String],
) -> Vec<String> {
    let field = |step_id: &str, selector: &str, value: &ReplacementValue| {
        let step = experiment.steps.iter().find(|step| step.id == step_id);
        if let ReplacementValue::Edited(edits) = value {
            let source = step
                .and_then(|step| step.output_source(selector))
                .map(|reference| format!(" (value from {reference})"))
                .unwrap_or_default();
            return format!("{selector}: {}{source}", crate::mutation::edit::describe(edits));
        }
        let old = step.and_then(|step| baseline(step, selector)).as_ref().and_then(inspect::replacement_text);
        let removed = if step.is_some_and(|step| is_variable(step, selector)) { "unset" } else { "removed" };
        let target = selector.strip_prefix(FILE_SELECTOR_PREFIX).unwrap_or(selector);
        inspect::change_line(target, inspect::replacement_text(value).as_deref(), old.as_deref(), removed)
    };
    let lines = match plan {
        ExecutedPlan::Baseline => Vec::new(),
        ExecutedPlan::Variant { step_id, selector, replacement, .. } => vec![field(step_id, selector, replacement)],
        ExecutedPlan::Fuzz { step_id, replacements, json_example, .. } => replacements
            .iter()
            .map(|(selector, value)| field(step_id, selector, value))
            .chain(json_example.as_ref().map(example_change))
            .collect(),
        ExecutedPlan::Envar { step_id, variable, value, .. } => vec![field(step_id, variable, &envar_replacement(value))],
        ExecutedPlan::EnvFile { file, name, .. } => vec![format!("{file}: {name}")],
        ExecutedPlan::Malform { malformation, .. } => vec![format!("malform {}", malformation.name())],
        ExecutedPlan::BodyCase { case, .. } => vec![format!("body {}", case.name())],
        ExecutedPlan::Example { example_id, .. } => vec![format!("example {example_id}")],
        ExecutedPlan::Corpus(reference) => vec![format!(
            "{}: line {}, repetition {}",
            reference.field,
            reference.line,
            reference.iteration + 1
        )],
    };
    lines.iter().map(|line| inspect::show(line, hidden)).collect()
}

fn is_variable(step: &Step, selector: &str) -> bool {
    step.protocol.definition().runs_processes && !selector.starts_with(FILE_SELECTOR_PREFIX)
}

fn example_change(example: &JsonExample) -> String {
    match example {
        JsonExample::Rename { key, destination } => format!("key {key} renamed to {destination}"),
        JsonExample::Syntax { fixture } => format!("body: {fixture:?}"),
        JsonExample::Edits { edits } => format!("body: {}", crate::mutation::edit::describe(edits)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutation::edit::TextEdit;
    use crate::adapters::http::contract;
    use crate::experiment::types::JsonSyntaxFixture;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn experiment() -> Experiment {
        let examples = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples");
        let raw = crate::config::load(&examples.join("create-record/experiment.yaml")).unwrap();
        let contract = contract::load_contract(&examples.join("create-record/openapi.yaml")).unwrap();
        let contracts: HashMap<_, _> = [("./openapi.yaml".to_string(), contract)].into_iter().collect();
        crate::experiment::resolve_experiment(raw, &contracts, &examples).unwrap()
    }

    fn baseline(_: &Step, selector: &str) -> Option<ReplacementValue> {
        match selector {
            "body.title" => Some(ReplacementValue::JsonString("Default".into())),
            "APP_MODE" => Some(ReplacementValue::JsonString("dev".into())),
            _ => None,
        }
    }

    fn variant(selector: &str, replacement: ReplacementValue) -> ExecutedPlan {
        ExecutedPlan::Variant { step_id: "post_record".into(), selector: selector.into(), replacement, replay: None }
    }

    fn fuzz(replacements: Vec<(String, ReplacementValue)>, json_example: Option<JsonExample>) -> ExecutedPlan {
        ExecutedPlan::Fuzz {
            step_id: "post_record".into(),
            replacements,
            origins: Vec::new(),
            seed: 1,
            iteration: 2,
            generator: 2,
            max_fields: None,
            key_expectation: None,
            json_example,
        }
    }

    #[test]
    fn each_case_kind_says_what_it_changed() {
        let experiment = experiment();
        let describe = |plan: &ExecutedPlan| describe(&experiment, plan, baseline, &[]);
        assert!(describe(&ExecutedPlan::Baseline).is_empty());
        assert_eq!(
            describe(&variant("body.title", ReplacementValue::JsonString("x".into()))),
            [r#"body.title = "x"   (was: "Default")"#]
        );
        assert_eq!(describe(&variant("body.title", ReplacementValue::Absent)), [r#"body.title removed   (was: "Default")"#]);
        assert_eq!(
            describe(&variant("file:config.json:limit", ReplacementValue::JsonValue(serde_json::json!(-1)))),
            ["config.json:limit = -1"]
        );
        assert_eq!(
            describe(&fuzz(
                vec![
                    ("body.title".into(), ReplacementValue::JsonValue(serde_json::json!(7))),
                    ("header.X-Key".into(), ReplacementValue::HeaderAscii("k".into())),
                ],
                Some(JsonExample::Rename { key: "title".into(), destination: "TITLE".into() }),
            )),
            [r#"body.title = 7   (was: "Default")"#, r#"header.X-Key = "k""#, "key title renamed to TITLE"]
        );
        let insert = TextEdit::Insert { at: 1, text: "x".into() };
        let flip = TextEdit::Flip { at: 1, with: 'a', or: 'b' };
        assert_eq!(describe(&fuzz(Vec::new(), Some(JsonExample::Edits { edits: vec![insert.clone(), flip.clone()] }))), ["body: 2 random edits"]);
        assert_eq!(describe(&fuzz(Vec::new(), Some(JsonExample::Edits { edits: vec![flip] }))), ["body: 1 character flipped"]);
        assert_eq!(
            describe(&fuzz(Vec::new(), Some(JsonExample::Syntax { fixture: JsonSyntaxFixture::TrailingComma }))),
            ["body: TrailingComma"]
        );
        let malformation = crate::adapters::http_raw::Malformation::ALL[0];
        assert_eq!(
            describe(&ExecutedPlan::Malform { step_id: "post_record".into(), malformation }),
            [format!("malform {}", malformation.name())]
        );
        assert_eq!(
            describe(&ExecutedPlan::BodyCase {
                step_id: "post_record".into(),
                case: crate::mutation::body::BodyCase::Flips { count: 3, repeat: 2 },
            }),
            ["body flips 3 #2"]
        );
    }

    #[test]
    fn environment_changes_say_unset_and_secrets_stay_hidden() {
        let mut experiment = experiment();
        experiment.steps[2].protocol = crate::experiment::types::ProtocolKind::Cli;
        let envar = |value: Option<&str>| ExecutedPlan::Envar {
            step_id: "post_record".into(),
            variable: "APP_MODE".into(),
            case: crate::artifacts::EnvarCase::Unset,
            value: value.map(str::to_owned),
        };
        assert_eq!(describe(&experiment, &envar(None), baseline, &[]), [r#"APP_MODE unset   (was: "dev")"#]);
        assert_eq!(describe(&experiment, &envar(Some("prod")), baseline, &[]), [r#"APP_MODE = "prod"   (was: "dev")"#]);

        let secret = vec!["s3cret-token".to_owned()];
        let shown = describe(&experiment, &envar(Some("s3cret-token")), baseline, &secret);
        assert_eq!(shown, [r#"APP_MODE = "[hidden]"   (was: "dev")"#]);

        let long = describe(&experiment, &variant("body.title", ReplacementValue::JsonString("a".repeat(500))), baseline, &[]);
        assert!(long[0].contains("… (502 characters)"), "{long:?}");
    }
}
