use std::path::{Path, PathBuf};

use regex::Regex;

const OWNERS: [&str; 3] = ["src/adapters/", "src/observation/mod.rs", "src/experiment/types.rs"];

struct Rule {
    name: &'static str,
    pattern: &'static str,
}

const RULES: [Rule; 7] = [
    Rule { name: "matches on a protocol variant", pattern: r"ProtocolKind::(Http|HttpRaw|Cli)\b" },
    Rule { name: "matches on an observation variant", pattern: r"StepObservation::(Http|Cli)\b" },
    Rule { name: "reads a protocol's observation type", pattern: r"\bas_(http|cli)\b" },
    Rule { name: "matches on a step target variant", pattern: r"StepTarget::(Http|Cli)\b" },
    Rule { name: "names a protocol as text", pattern: r#""(http_raw|cli)""# },
    Rule { name: "compares a protocol name", pattern: r#"protocol(\.as_str\(\))?\s*(==|!=)\s*"|match [\w.]*protocol\.as_str\(\)"# },
    Rule { name: "reads a protocol's step target", pattern: r"\.(http|cli|file)\(\)|Step::(http|cli|file)\b" },
];

fn production_code(text: &str) -> &str {
    let test_module = Regex::new(r"(?m)^#\[cfg\(test\)\]\s*\n\s*mod ").unwrap();
    test_module.find(text).map_or(text, |found| &text[..found.start()])
}

fn violations(path: &str, text: &str) -> Vec<String> {
    if OWNERS.iter().any(|owner| path.starts_with(owner)) {
        return Vec::new();
    }
    let rules: Vec<(&str, Regex)> = RULES.iter().map(|rule| (rule.name, Regex::new(rule.pattern).unwrap())).collect();
    let mut found = Vec::new();
    for (index, line) in production_code(text).lines().enumerate() {
        for (name, pattern) in &rules {
            if pattern.is_match(line) {
                found.push(format!("{path}:{}: {name}: {}", index + 1, line.trim()));
            }
        }
    }
    found
}

fn rust_files(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

#[test]
fn only_the_adapters_know_which_protocol_a_step_uses() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    let found: Vec<String> = files
        .iter()
        .flat_map(|file| {
            let path = file.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            violations(&path, &std::fs::read_to_string(file).unwrap())
        })
        .collect();
    assert!(
        found.is_empty(),
        "protocol knowledge leaked outside src/adapters/ (doc/architecture.md, \"Agregar un protocolo o un formato\"):\n{}",
        found.join("\n")
    );
}

#[test]
fn the_check_flags_each_kind_of_leak_and_ignores_owners_and_tests() {
    let leaks = r#"fn f(step: &Step) {
    if step.protocol == ProtocolKind::Cli {}
    if let Some(StepObservation::Http(response)) = observation {}
    let run = observation.as_cli();
    let StepTarget::Http(http) = &step.target else { return };
    let name = "http_raw";
    if raw.protocol != "http" {}
    match step.protocol.as_str() {}
    let service = step.cli()?.setup.service;
}
"#;
    let found = violations("src/evaluation/example.rs", leaks);
    assert_eq!(found.len(), 8, "{found:#?}");
    assert!(violations("src/adapters/http/example.rs", leaks).is_empty());
    let parse_and_mutators = "let kind = ProtocolKind::parse(name);\nif raw.r#use == \"http\" {}\n";
    assert!(violations("src/experiment/example.rs", parse_and_mutators).is_empty());
    let in_tests = format!("fn ok() {{}}\n\n#[cfg(test)]\nmod tests {{\n{leaks}}}\n");
    assert!(violations("src/evaluation/example.rs", &in_tests).is_empty());
}
