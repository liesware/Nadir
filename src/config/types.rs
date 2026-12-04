use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawExperiment {
    pub version: u8,
    pub experiment: RawExperimentBlock,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawExperimentBlock {
    pub name: String,
    pub max_cases: u16,
    #[serde(default)]
    pub exploration: Option<RawExploration>,
    #[serde(default)]
    pub target: Option<RawTarget>,
    #[serde(alias = "adapters")]
    pub protocols: RawProtocols,
    pub steps: Vec<RawStep>,
    #[serde(default)]
    pub hidden: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawExploration {
    pub strategy: String,
    #[serde(default)]
    pub max_execs: Option<u32>,
    #[serde(default)]
    pub duration_s: Option<u32>,
    #[serde(default)]
    pub seed: Option<u64>,
    #[serde(default)]
    pub max_fields: Option<u16>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawTarget {
    pub command: Vec<String>,
    pub ready: RawReady,
    #[serde(default)]
    pub coverage: Option<RawCoverage>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub workdir: Option<RawTargetWorkdir>,
    #[serde(default)]
    pub restart: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawReady {
    pub path: String,
    #[serde(default = "default_ready_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_ready_timeout_ms() -> u64 {
    10000
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawCoverage {
    pub transport: String,
    #[serde(default = "default_map_size")]
    pub map_size: usize,
}

fn default_map_size() -> usize {
    65536
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawProtocols {
    #[serde(default)]
    pub http: Option<RawHttpProtocol>,
    #[serde(default)]
    pub cli: Option<RawCliProtocol>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawHttpProtocol {
    pub base_url: String,
    pub openapi: String,
    #[serde(default = "default_http_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub max_path_chars: Option<usize>,
    #[serde(default)]
    pub remote: bool,
    #[serde(default)]
    pub tls_skip_verify: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawCliProtocol {
    #[serde(default = "default_cli_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_http_timeout_ms() -> u64 {
    2000
}

fn default_cli_timeout_ms() -> u64 {
    5000
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawStep {
    pub id: String,
    #[serde(alias = "adapter")]
    pub protocol: String,
    pub format: Option<String>,
    pub operation_id: Option<String>,
    pub operation_path: Option<String>,
    pub body_example: Option<serde_json::Value>,
    #[serde(default)]
    pub bind: Option<HashMap<String, serde_json::Value>>,
    #[serde(default)]
    pub auth: Option<RawAuth>,
    #[serde(default)]
    pub outputs: Option<HashMap<String, RawOutput>>,
    #[serde(default)]
    pub cases: Option<RawStepCases>,
    #[serde(default)]
    pub oracles: Vec<RawOracle>,
    #[serde(default)]
    pub print: Option<bool>,
    #[serde(default)]
    pub debug: Option<RawDebug>,
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub workdir: Option<RawWorkdir>,
    #[serde(default)]
    pub service: Option<RawService>,
    #[serde(default)]
    pub concurrent: Option<RawConcurrent>,
    #[serde(default)]
    pub write: Option<Vec<RawCopy>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawConcurrent {
    #[serde(default)]
    pub copies: Option<u32>,
    #[serde(default)]
    pub variants: Option<Vec<HashMap<String, serde_json::Value>>>,
    #[serde(default)]
    pub group: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawWorkdir {
    #[serde(default)]
    pub copy: Vec<RawCopy>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawTargetWorkdir {
    #[serde(default)]
    pub copy: Vec<RawCopy>,
    #[serde(default)]
    pub program_files: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RawCopy {
    Same(String),
    Renamed { from: String, to: String },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawService {
    pub ready: RawServiceReady,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawServiceReady {
    pub url: String,
    #[serde(default = "default_service_ready_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub tls_skip_verify: bool,
}

fn default_service_ready_ms() -> u64 {
    3000
}

#[derive(Debug)]
pub enum RawDebug {
    Enabled(bool),
    Auto(RawDebugAuto),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawDebugAuto {
    pub auto: u32,
}

impl<'de> Deserialize<'de> for RawDebug {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Enabled(bool),
            Auto(RawDebugAuto),
        }
        match Form::deserialize(deserializer) {
            Ok(Form::Enabled(enabled)) => Ok(Self::Enabled(enabled)),
            Ok(Form::Auto(auto)) => Ok(Self::Auto(auto)),
            Err(_) => Err(serde::de::Error::custom(
                "debug must be true, false or {auto: N} with N in seconds \
                 (for auto write `debug: {auto: 10}`; `debug: true` cannot also hold auto)",
            )),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawAuth {
    pub bearer: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawOutput {
    pub from: String,
    #[serde(default, deserialize_with = "deserialize_present_status")]
    pub when_status: Option<serde_json::Value>,
    #[serde(default)]
    pub secret: bool,
}

fn deserialize_present_status<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawStepCases {
    #[serde(default)]
    pub mutators: Vec<RawMutator>,
    #[serde(default)]
    pub examples: Vec<RawExample>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawExample {
    pub id: String,
    pub field: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    pub value: Option<serde_json::Value>,
    pub syntax: Option<String>,
    pub expect_status: u16,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawMutator {
    pub r#use: String,
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    #[serde(default)]
    pub values: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub mode: Option<String>,
    pub path: Option<String>,
    pub repetitions: Option<u16>,
    pub seed: Option<u64>,
    pub length: Option<RawLength>,
    pub keys: Option<Vec<String>>,
    pub rename_to: Option<Vec<String>>,
    pub expect_status: Option<u16>,
    #[serde(default)]
    pub only: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_envar_variables")]
    pub variables: Option<EnvarVariables>,
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub limits: Option<RawEnvLimits>,
    #[serde(default)]
    pub prohibited: Option<Vec<String>>,
    #[serde(default)]
    pub edits: Option<RawEdits>,
    pub flips: Option<RawFlips>,
    #[serde(default)]
    pub byte_sizes: Option<Vec<u64>>,
    #[serde(default)]
    pub sizes: Option<RawMalformSizes>,
    #[serde(default)]
    pub expect: Option<RawMutatorExpect>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum RawMutatorExpect {
    Keyword(String),
    Assert(Box<RawMutatorAssert>),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawMutatorAssert {
    #[serde(rename = "when", default)]
    pub r#when: Option<RawWhenBlock>,
    pub select: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    pub equals: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub one_of: Option<Vec<serde_json::Value>>,
    #[serde(default, deserialize_with = "present_value")]
    pub not_equals: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub matches: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    pub length_equals: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub contains: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub not_contains: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub each: Option<Box<RawExpectBlock>>,
    #[serde(default, deserialize_with = "present_value")]
    pub count: Option<Box<RawCountBlock>>,
    #[serde(default, deserialize_with = "present_value")]
    pub exists: Option<bool>,
    #[serde(default, deserialize_with = "present_value")]
    pub absent: Option<bool>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawMalformSizes {
    pub uri: Option<usize>,
    pub header: Option<usize>,
    pub headers: Option<usize>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(untagged)]
pub enum RawFlips {
    Count(u16),
    Range(RawFlipRange),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawFlipRange {
    pub min: u16,
    pub max: u16,
    #[serde(default)]
    pub each: Option<u16>,
}

impl RawFlips {
    pub fn bounds(self) -> (u16, u16, Option<u16>) {
        match self {
            Self::Count(count) => (count, count, None),
            Self::Range(range) => (range.min, range.max, range.each),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawEdits {
    pub max: usize,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawEnvLimits {
    pub file_bytes: Option<usize>,
    pub value_bytes: Option<usize>,
    pub name_bytes: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum EnvarVariables {
    List(Vec<String>),
    Map(HashMap<String, EnvarRule>),
    All,
    Spec,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvarRule {
    #[serde(default, deserialize_with = "present_value")]
    pub value: Option<serde_json::Value>,
    #[serde(default)]
    pub values: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub path: Option<String>,
}

impl<'de> serde::Deserialize<'de> for EnvarVariables {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;

        struct EnvarVariablesVisitor;

        impl<'de> de::Visitor<'de> for EnvarVariablesVisitor {
            type Value = EnvarVariables;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a list of variable names, a map from name to rule, 'all' or 'spec'")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                match value {
                    "all" => Ok(EnvarVariables::All),
                    "spec" => Ok(EnvarVariables::Spec),
                    other => Err(E::custom(format!("variables: '{other}' (expected a list, a map, 'all' or 'spec')"))),
                }
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let mut names = Vec::new();
                while let Some(name) = seq.next_element::<String>()? {
                    names.push(name);
                }
                if names.is_empty() {
                    return Err(de::Error::invalid_length(0, &"at least one variable"));
                }
                Ok(EnvarVariables::List(names))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut rules = HashMap::new();
                while let Some((name, rule)) = map.next_entry::<String, EnvarRule>()? {
                    rules.insert(name, rule);
                }
                if rules.is_empty() {
                    return Err(de::Error::invalid_length(0, &"at least one variable"));
                }
                Ok(EnvarVariables::Map(rules))
            }
        }

        deserializer.deserialize_any(EnvarVariablesVisitor)
    }
}

fn deserialize_envar_variables<'de, D>(deserializer: D) -> Result<Option<EnvarVariables>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<EnvarVariables>::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLength {
    pub reference: Option<usize>,
    pub max: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawOracle {
    #[serde(default)]
    pub id: Option<String>,
    pub r#use: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub setup: Option<bool>,
    #[serde(default)]
    pub select: Option<String>,
    #[serde(rename = "when")]
    #[serde(default)]
    pub r#when: Option<RawWhenBlock>,
    #[serde(default)]
    pub expect: Option<RawExpectBlock>,
    #[serde(default)]
    pub record_reference: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawWhenBlock {
    pub select: String,
    pub equals: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawCountBlock {
    pub matching: RawExpectBlock,
    #[serde(default)]
    pub equals: Option<usize>,
    #[serde(default)]
    pub at_most: Option<usize>,
    #[serde(default)]
    pub at_least: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawExpectBlock {
    #[serde(default, deserialize_with = "present_value")]
    pub equals: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub one_of: Option<Vec<serde_json::Value>>,
    #[serde(default, deserialize_with = "present_value")]
    pub not_equals: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub matches: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    pub length_equals: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub contains: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub not_contains: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_value")]
    pub each: Option<Box<RawExpectBlock>>,
    #[serde(default, deserialize_with = "present_value")]
    pub count: Option<Box<RawCountBlock>>,
    #[serde(default, deserialize_with = "present_value")]
    pub exists: Option<bool>,
    #[serde(default, deserialize_with = "present_value")]
    pub absent: Option<bool>,
}

fn present_value<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}
