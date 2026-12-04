use std::collections::HashMap;

use crate::experiment::selectors::{InputSelector, ObservationSelector, OutputSource, Reference};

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
                if !found.iter().any(|(known, fallback)| known == name && fallback == default) {
                    found.push((name.clone(), default.clone()));
                }
            }
        };
        for step in &self.steps {
            for overrides in step.copy_overrides() {
                for reference in step.input_references(overrides) {
                    add(reference);
                }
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
    pub workdir_copy: Option<Vec<(String, String)>>,
    pub workdir_program_files: Vec<String>,
    pub restart: TargetRestart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetRestart {
    EachRun,
    EachCase,
}

impl TargetConfig {
    pub fn state_policy(&self) -> &'static str {
        match (&self.workdir_copy, self.restart) {
            (None, _) => "best_effort",
            (Some(_), TargetRestart::EachRun) => "fresh_each_run",
            (Some(_), TargetRestart::EachCase) => "fresh_each_case",
        }
    }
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
    pub tls_skip_verify: bool,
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
    pub target: StepTarget,
    pub bindings: Vec<Binding>,
    pub auth: Option<AuthConfig>,
    pub outputs: Vec<OutputDecl>,
    pub mutators: Vec<MutatorDecl>,
    pub corpora: Vec<crate::mutation::text::Corpus>,
    pub key_mutators: Vec<crate::mutation::fuzz::KeyMutator>,
    pub oracles: Vec<OracleDecl>,
    pub examples: Vec<ExampleCase>,
    pub print: bool,
    pub debug: Option<DebugMode>,
    pub concurrency: Option<Concurrency>,
}

#[derive(Debug, Clone)]
pub enum StepTarget {
    Http(HttpTarget),
    Cli(CliTarget),
    File(FileTarget),
}

#[derive(Debug, Clone)]
pub struct FileTarget {
    pub writes: Vec<(String, String)>,
    pub dir: std::path::PathBuf,
}

#[derive(Debug, Clone)]
pub struct HttpTarget {
    pub operation_key: String,
    pub body_example: Option<serde_json::Value>,
    pub declared_statuses: Vec<u16>,
}

#[derive(Debug, Clone)]
pub struct CliTarget {
    pub command: Option<Vec<String>>,
    pub env_config: Option<HashMap<String, String>>,
    pub setup: CliSetup,
}

impl Step {
    pub fn http(&self) -> Option<&HttpTarget> {
        match &self.target {
            StepTarget::Http(http) => Some(http),
            StepTarget::Cli(_) | StepTarget::File(_) => None,
        }
    }

    pub fn cli(&self) -> Option<&CliTarget> {
        match &self.target {
            StepTarget::Cli(cli) => Some(cli),
            StepTarget::Http(_) | StepTarget::File(_) => None,
        }
    }

    pub fn file(&self) -> Option<&FileTarget> {
        match &self.target {
            StepTarget::File(file) => Some(file),
            StepTarget::Http(_) | StepTarget::Cli(_) => None,
        }
    }

    pub fn operation_key(&self) -> Option<&str> {
        self.http().map(|http| http.operation_key.as_str())
    }

    pub fn declared_statuses(&self) -> &[u16] {
        self.http().map_or(&[], |http| http.declared_statuses.as_slice())
    }

    pub fn service(&self) -> Option<&ServiceConfig> {
        self.cli().and_then(|cli| cli.setup.service.as_ref())
    }

    pub fn file_source(&self, destination: &str) -> Option<&str> {
        let entries = match &self.target {
            StepTarget::Cli(cli) => cli.setup.workdir_copy.as_deref()?,
            StepTarget::File(file) => file.writes.as_slice(),
            StepTarget::Http(_) => return None,
        };
        entries.iter().find(|(_, to)| to == destination).map(|(from, _)| from.as_str())
    }

    pub fn env_config(&self) -> Option<&HashMap<String, String>> {
        self.cli().and_then(|cli| cli.env_config.as_ref())
    }
}

#[derive(Debug, Clone)]
pub struct Concurrency {
    pub copies: Vec<Vec<Binding>>,
    pub group: Option<String>,
}

impl Concurrency {
    pub const MAX_COPIES: usize = 32;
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
    pub tls_skip_verify: bool,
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
    Edits { edits: Vec<crate::mutation::edit::TextEdit> },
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
    File,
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
    pub from: OutputSource,
    pub when_status: Option<Vec<u16>>,
    pub secret: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ReplacementValue {
    JsonString(String),
    HeaderAscii(String),
    JsonValue(serde_json::Value),
    Absent,
    Edited(Vec<crate::mutation::edit::TextEdit>),
}

impl PartialEq for ReplacementValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::JsonString(a), Self::JsonString(b)) => a == b,
            (Self::HeaderAscii(a), Self::HeaderAscii(b)) => a == b,
            (Self::JsonValue(a), Self::JsonValue(b)) => a == b,
            (Self::Absent, Self::Absent) => true,
            (Self::Edited(a), Self::Edited(b)) => a == b,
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
            Self::Edited(edits) => {
                if let Ok(s) = serde_json::to_string(edits) {
                    s.hash(state);
                }
            }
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
        expect: Option<MutatorExpect>,
    },
    Http {
        fields: Vec<HttpField>,
        mode: ValueMode,
        values: Vec<String>,
        field_schemas: HashMap<String, FieldSchema>,
        lines: Option<ValueLines>,
        methods: Vec<crate::adapters::http::contract::HttpMethod>,
        expect: Option<MutatorExpect>,
    },
    Body {
        alphabet: crate::mutation::text::Alphabet,
        plan: Option<crate::mutation::body::EditPlan>,
        byte_sizes: Vec<usize>,
        file: Option<BodyFile>,
        expect: Option<MutatorExpect>,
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
}

#[derive(Debug, Clone)]
pub struct BodyFile {
    pub file: String,
    pub base: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MutatorExpect {
    Refuses,
    Assert(Box<OracleDecl>),
}

impl Step {
    pub(crate) fn copy_overrides(&self) -> impl Iterator<Item = &[Binding]> {
        let copies = self.concurrency.as_ref().map_or(&[][..], |concurrent| concurrent.copies.as_slice());
        copies.iter().map(Vec::as_slice).chain(copies.is_empty().then_some(&[][..]))
    }

    pub(crate) fn effective_bindings<'a>(&'a self, overrides: &'a [Binding]) -> impl Iterator<Item = &'a Binding> {
        self.bindings.iter()
            .filter(move |binding| !overrides.iter().any(|replacement| {
                match (&replacement.selector, &binding.selector) {
                    (InputSelector::HeaderParam(left), InputSelector::HeaderParam(right)) => left.eq_ignore_ascii_case(right),
                    (left, right) => left == right,
                }
            }))
            .chain(overrides)
    }

    pub(crate) fn input_references<'a>(&'a self, overrides: &'a [Binding]) -> impl Iterator<Item = &'a Reference> {
        self.effective_bindings(overrides)
            .flat_map(|binding| binding.value.references())
            .chain(self.auth.iter().map(|auth| &auth.bearer))
    }

    pub fn output_source(&self, selector: &str) -> Option<&crate::experiment::selectors::Reference> {
        use crate::experiment::selectors::{parse_input_selector, InputSelector, Reference};
        let target = parse_input_selector(selector).ok()?;
        self.bindings.iter().find_map(|binding| {
            let same = match (&binding.selector, &target) {
                (InputSelector::HeaderParam(bound), InputSelector::HeaderParam(name)) => bound.eq_ignore_ascii_case(name),
                (bound, name) => bound == name,
            };
            match &binding.value {
                BindingValue::Reference(reference @ Reference::StepOutput { .. }) if same => Some(reference),
                _ => None,
            }
        })
    }
}

impl MutatorDecl {
    pub fn expect(&self) -> Option<&MutatorExpect> {
        match self {
            Self::Json { expect, .. } | Self::Http { expect, .. } | Self::Body { expect, .. } => expect.as_ref(),
            _ => None,
        }
    }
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
    Method,
}

pub const METHOD_SELECTOR: &str = "method";

impl HttpField {
    pub fn parse(selector: &str) -> Option<Self> {
        if selector == METHOD_SELECTOR {
            return Some(Self::Method);
        }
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
            Self::Method => METHOD_SELECTOR.to_owned(),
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
    Methods,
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

impl ExpectCondition {
    pub fn expected(&self) -> &[Expected] {
        match self {
            Self::Equals(expected)
            | Self::NotEquals(expected)
            | Self::LengthEquals(expected)
            | Self::Contains(expected)
            | Self::NotContains(expected) => {
                std::slice::from_ref(expected)
            }
            Self::OneOf(options) => options,
            Self::Each { condition, .. } | Self::Count { condition, .. } => condition.expected(),
            _ => &[],
        }
    }

    pub fn outputs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.expected().iter().filter_map(|expected| match expected {
            Expected::Output { step_id, output_name } => Some((step_id.as_str(), output_name.as_str())),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WhenCondition {
    pub select: ObservationSelector,
    pub equals: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expected {
    Literal(Value),
    CaseId,
    Output { step_id: String, output_name: String },
}

impl std::fmt::Display for Expected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Literal(value) => write!(f, "{value}"),
            Self::CaseId => write!(f, "${{case.id}}"),
            Self::Output { step_id, output_name } => write!(f, "${{steps.{step_id}.outputs.{output_name}}}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Pattern {
    source: String,
    regex: regex::Regex,
}

impl Pattern {
    pub fn new(source: &str) -> Result<Self, String> {
        if source.contains("${steps.") {
            return Err("matches takes a regex, not a value from another step; compare values with equals or contains".into());
        }
        regex::Regex::new(source)
            .map(|regex| Self { source: source.to_owned(), regex })
            .map_err(|error| format!("matches: invalid regex: {error}"))
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.regex.is_match(text)
    }
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl std::fmt::Display for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "/{}/", self.source)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountComparison {
    Equals(usize),
    AtMost(usize),
    AtLeast(usize),
}

impl CountComparison {
    pub fn accepts(self, found: usize) -> bool {
        match self {
            Self::Equals(count) => found == count,
            Self::AtMost(count) => found <= count,
            Self::AtLeast(count) => found >= count,
        }
    }
}

impl std::fmt::Display for CountComparison {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Equals(count) => write!(f, "exactly {count}"),
            Self::AtMost(count) => write!(f, "at most {count}"),
            Self::AtLeast(count) => write!(f, "at least {count}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExpectCondition {
    Equals(Expected),
    OneOf(Vec<Expected>),
    NotEquals(Expected),
    Matches(Pattern),
    LengthEquals(Expected),
    Contains(Expected),
    NotContains(Expected),
    Each { condition: Box<ExpectCondition>, paired: Vec<(String, String)> },
    Count { condition: Box<ExpectCondition>, comparison: CountComparison },
    Exists,
    Absent,
    Rejected,
    Handled,
    Refused,
    StartsWithDefault,
    EndsCleanly,
    RefusesFile,
    ClientError,
}
