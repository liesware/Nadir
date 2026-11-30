use std::collections::HashMap;

use crate::experiment::selectors::{InputSelector, ObservationSelector, Reference};

use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Experiment {
    pub name: String,
    pub max_cases: MaxCases,
    pub exploration: ExplorationConfig,
    pub target: Option<TargetConfig>,
    pub protocols: ProtocolConfigs,
    pub steps: Vec<Step>,
    pub hidden: Vec<String>,
}

impl Experiment {
    pub fn env_references(&self) -> Vec<(String, Option<String>)> {
        use crate::experiment::selectors::{parse_binding_value, BindingParseResult, Reference};
        let mut found: Vec<(String, Option<String>)> = Vec::new();
        let mut add = |reference: &Reference| {
            if let Reference::Env { name, default } = reference {
                if !found.iter().any(|(known, _)| known == name) {
                    found.push((name.clone(), default.clone()));
                }
            }
        };
        for step in &self.steps {
            for binding in &step.bindings {
                match &binding.value {
                    BindingValue::Reference(reference) => add(reference),
                    BindingValue::Composite(parts) => parts.iter().for_each(|part| {
                        if let CompositePart::Reference(reference) = part {
                            add(reference);
                        }
                    }),
                    BindingValue::Literal(_) => {}
                }
            }
            if let Some(auth) = &step.auth {
                add(&auth.bearer);
            }
        }
        if let Some(target) = &self.target {
            for text in target.command.iter().chain(target.env.values()) {
                match parse_binding_value(&serde_json::Value::String(text.clone())) {
                    BindingParseResult::Reference(reference) => add(&reference),
                    BindingParseResult::Composite(parts) => parts.iter().for_each(|part| {
                        if let CompositePart::Reference(reference) = part {
                            add(reference);
                        }
                    }),
                    _ => {}
                }
            }
        }
        found
    }
}

pub const MAX_CASES_LIMIT: u16 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxCases(pub(crate) u16);

impl MaxCases {
    pub fn new(v: u16) -> Self {
        Self(v.clamp(1, MAX_CASES_LIMIT))
    }

    pub fn get(&self) -> u16 {
        self.0
    }
}

#[derive(Debug, Clone)]
pub struct ExplorationConfig {
    pub strategy: ExplorationStrategy,
}

#[derive(Debug, Clone)]
pub enum ExplorationStrategy {
    Enumerate,
    Fuzz {
        max_execs: u32,
        duration_s: u32,
        seed: Option<u64>,
        max_fields: Option<u16>,
    },
}

#[derive(Debug, Clone)]
pub struct TargetConfig {
    pub command: Vec<String>,
    pub ready: ReadyConfig,
    pub coverage: Option<CoverageConfig>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ReadyConfig {
    pub path: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct CoverageConfig {
    pub transport: CoverageTransport,
    pub map_size: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageTransport {
    MmapFile,
    AflShm,
}

#[derive(Debug, Clone)]
pub struct ProtocolConfigs {
    pub http: Option<HttpProtocolConfig>,
    pub cli: Option<CliProtocolConfig>,
}

#[derive(Debug, Clone)]
pub struct HttpProtocolConfig {
    pub base_url: String,
    pub openapi_path: String,
    pub timeout_ms: u64,
    pub max_path_chars: usize,
    pub remote: bool,
}

pub const DEFAULT_MAX_PATH_CHARS: usize = 4096;
pub const MAX_PATH_CHARS_LIMIT: usize = 65_534;

#[derive(Debug, Clone)]
pub struct CliProtocolConfig {
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub id: String,
    pub protocol: ProtocolKind,
    pub format: crate::formats::PayloadFormat,
    pub operation_key: String,
    pub body_example: Option<serde_json::Value>,
    pub bindings: Vec<Binding>,
    pub auth: Option<AuthConfig>,
    pub outputs: Vec<OutputDecl>,
    pub mutators: Vec<MutatorDecl>,
    pub corpora: Vec<crate::mutation::text::Corpus>,
    pub key_mutators: Vec<crate::mutation::fuzz::KeyMutator>,
    pub oracles: Vec<OracleDecl>,
    pub examples: Vec<ExampleCase>,
    pub declared_statuses: Vec<u16>,
    pub print: bool,
    pub debug: Option<DebugMode>,
    pub command: Option<Vec<String>>,
    pub env_config: Option<HashMap<String, String>>,
    pub cli: Option<CliSetup>,
}

#[derive(Debug, Clone, Default)]
pub struct CliSetup {
    pub dir: std::path::PathBuf,
    pub from_env_file: Vec<String>,
    pub env_file: Option<String>,
    pub workdir_copy: Option<Vec<(String, String)>>,
    pub service: Option<ServiceConfig>,
}

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub ready_url: url::Url,
    pub ready_timeout: std::time::Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugMode {
    Manual,
    Auto(std::time::Duration),
}

pub const MAX_DEBUG_AUTO_S: u32 = 3600;

#[derive(Debug, Clone)]
pub struct ExampleCase {
    pub id: String,
    pub action: ExampleAction,
    pub expect_status: u16,
}

impl ExampleCase {
    pub(crate) fn json_example(&self) -> Option<&JsonExample> {
        match &self.action {
            ExampleAction::Json(example) => Some(example),
            ExampleAction::Field { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ExampleAction {
    Field { path: String, value: Value },
    Json(JsonExample),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JsonExample {
    Rename { key: String, destination: String },
    Syntax { fixture: JsonSyntaxFixture },
    Edits { edits: Vec<crate::mutation::body::BodyEdit> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JsonSyntaxFixture {
    IncompleteObject,
    TrailingComma,
    LeadingText,
    TrailingText,
}

impl JsonSyntaxFixture {
    pub(crate) fn bytes(self) -> &'static [u8] {
        match self {
            Self::IncompleteObject => b"{\"sample\":",
            Self::TrailingComma => b"{\"sample\":1,}",
            Self::LeadingText => b"x{}",
            Self::TrailingText => b"{}x",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtocolKind {
    Http,
    HttpRaw,
    Cli,
    #[cfg(test)]
    InMemory,
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub selector: InputSelector,
    pub value: BindingValue,
}

#[derive(Debug, Clone)]
pub enum BindingValue {
    Literal(Value),
    Reference(Reference),
    Composite(Vec<CompositePart>),
}

impl BindingValue {
    pub(crate) fn references(&self) -> impl Iterator<Item = &Reference> {
        let (reference, parts) = match self {
            Self::Reference(reference) => (Some(reference), &[][..]),
            Self::Composite(parts) => (None, parts.as_slice()),
            Self::Literal(_) => (None, &[][..]),
        };
        reference.into_iter().chain(parts.iter().filter_map(|part| match part {
            CompositePart::Reference(reference) => Some(reference),
            CompositePart::Literal(_) => None,
        }))
    }
}

#[derive(Debug, Clone)]
pub enum CompositePart {
    Literal(String),
    Reference(Reference),
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub bearer: Reference,
}

#[derive(Debug, Clone)]
pub struct OutputDecl {
    pub name: String,
    pub from: ObservationSelector,
    pub when_status: Option<Vec<u16>>,
    pub secret: bool,
}

#[derive(Debug, Clone)]
pub enum ReplacementValue {
    JsonString(String),
    HeaderAscii(String),
    JsonValue(serde_json::Value),
    Absent,
}

impl PartialEq for ReplacementValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::JsonString(a), Self::JsonString(b)) => a == b,
            (Self::HeaderAscii(a), Self::HeaderAscii(b)) => a == b,
            (Self::JsonValue(a), Self::JsonValue(b)) => a == b,
            (Self::Absent, Self::Absent) => true,
            _ => false,
        }
    }
}

impl Eq for ReplacementValue {}

impl std::hash::Hash for ReplacementValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::JsonString(s) => s.hash(state),
            Self::HeaderAscii(s) => s.hash(state),
            Self::JsonValue(v) => {
                if let Ok(s) = serde_json::to_string(v) {
                    s.hash(state);
                }
            }
            Self::Absent => {}
        }
    }
}

#[derive(Debug, Clone)]
pub enum MutatorDecl {
    Json {
        fields: Option<Vec<String>>,
        mode: ValueMode,
        values: Vec<Value>,
        field_schemas: HashMap<String, FieldSchema>,
        lines: Option<ValueLines>,
        file: Option<JsonFile>,
    },
    Http {
        fields: Vec<HttpField>,
        mode: ValueMode,
        values: Vec<String>,
        field_schemas: HashMap<String, FieldSchema>,
        lines: Option<ValueLines>,
    },
    Body {
        alphabet: crate::mutation::text::Alphabet,
        plan: crate::mutation::body::EditPlan,
        file: Option<BodyFile>,
    },
    EnvFile {
        file: String,
        base: Vec<u8>,
        base_sha256: String,
        cases: Vec<crate::adapters::cli::envbreak::EnvFileCase>,
    },
    Malform {
        malformations: Vec<crate::adapters::http_raw::Malformation>,
        sizes: crate::adapters::http_raw::MalformSizes,
    },
    Envar {
        variables: Vec<EnvarVariable>,
        skipped: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct JsonFile {
    pub file: String,
    pub base: Value,
    pub sha256: String,
    pub expect: Option<FileExpect>,
}

#[derive(Debug, Clone)]
pub struct BodyFile {
    pub file: String,
    pub base: String,
    pub expect: Option<FileExpect>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileExpect {
    Refuses,
    Assert(Box<OracleDecl>),
}

pub fn file_selector(file: &str, field: &str) -> String {
    format!("{FILE_SELECTOR_PREFIX}{file}:{field}")
}

pub const FILE_SELECTOR_PREFIX: &str = "file:";

pub fn parse_file_selector(selector: &str) -> Option<(&str, &str)> {
    selector.strip_prefix(FILE_SELECTOR_PREFIX)?.split_once(':')
}

#[derive(Debug, Clone)]
pub struct EnvarVariable {
    pub name: String,
    pub rule: EnvarVariableRule,
}

#[derive(Debug, Clone)]
pub enum EnvarVariableRule {
    Fixed(String),
    Values(Vec<String>),
    Text(crate::mutation::text::TextGenerator),
    File {
        path: String,
        sha256: String,
        lines: Vec<String>,
    },
    Spec(crate::adapters::cli::spec::SpecRule),
    Absent,
    Catalog { unconstrained: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueLines {
    pub path: String,
    pub sha256: String,
    pub lines: Vec<String>,
}

impl ValueLines {
    pub fn fingerprint(&self) -> u64 {
        u64::from_str_radix(&self.sha256[..16], 16).unwrap_or_default()
    }
}

pub fn envar_replacement(value: &Option<String>) -> ReplacementValue {
    match value {
        Some(text) => ReplacementValue::JsonString(text.clone()),
        None => ReplacementValue::Absent,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HttpField {
    Header(String),
    Path(String),
}

impl HttpField {
    pub fn parse(selector: &str) -> Option<Self> {
        let (location, name) = selector.split_once('.')?;
        if name.is_empty() {
            return None;
        }
        match location {
            "header" => Some(Self::Header(name.to_owned())),
            "path" => Some(Self::Path(name.to_owned())),
            _ => None,
        }
    }

    pub fn selector(&self) -> String {
        match self {
            Self::Header(name) => format!("header.{name}"),
            Self::Path(name) => format!("path.{name}"),
        }
    }

    pub fn is_header(&self) -> bool {
        matches!(self, Self::Header(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueMode {
    EdgeCases,
    Unconstrained,
    Schema,
    Text(crate::mutation::text::TextGenerator),
    Absent,
    Values,
    Lines,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldSchema {
    pub schema: Value,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OracleDecl {
    pub id: String,
    pub oracle_type: OracleType,
    pub kind: Option<OracleKind>,
    pub setup: bool,
    pub select: Option<ObservationSelector>,
    pub when_condition: Option<WhenCondition>,
    pub expect: Option<ExpectCondition>,
    pub record_reference: Option<ObservationSelector>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleType {
    OpenApi,
    OpenApiSchema,
    Assert,
    RecordAbsent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OracleKind {
    Security,
    Check,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WhenCondition {
    pub select: ObservationSelector,
    pub equals: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExpectCondition {
    Equals(Value),
    OneOf(Vec<Value>),
    Exists,
    Absent,
    Rejected,
    Handled,
    Refused,
    StartsWithDefault,
    EndsCleanly,
    RefusesFile,
}
