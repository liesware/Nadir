use serde::{Deserialize, Serialize};
use std::collections::HashMap;

mod regression;
mod replay_plan;

use crate::exploration::RunStopReason;
pub(crate) use regression::regression_record;
pub(crate) use replay_plan::{ReplayPlan, SavedCase, SavedExample};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub artifact_version: u32,
    pub experiment_name: String,
    pub experiment_fingerprint: Option<String>,
    pub openapi_fingerprints: HashMap<String, String>,
    pub baseline_case: Option<CaseRecord>,
    pub cases: Vec<CaseRecord>,
    pub discarded_attempts: Vec<DiscardRecord>,
    pub findings: Vec<FindingRecord>,
    pub counters: RunCounters,
    pub target_state_policy: String,
    pub stop_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<crate::evaluation::case::RunStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuzz: Option<FuzzRecord>,
    pub provenance: RunProvenance,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuzzRecord {
    pub seed: u64,
    pub executed: u64,
    pub kept: usize,
    pub incomplete: u64,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub responses: std::collections::BTreeMap<String, std::collections::BTreeMap<String, u64>>,
    #[serde(default)]
    pub signatures: usize,
    #[serde(default)]
    pub corpus: usize,
    #[serde(default)]
    pub derived: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unsaved_signatures: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FuzzCaseRef {
    pub seed: u64,
    pub iteration: u64,
    #[serde(default = "first_generator")]
    pub generator: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fields: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case: Option<crate::mutation::fuzz::FuzzCase>,
}

fn first_generator() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunProvenance {
    pub tool: String,
    pub tool_version: String,
    pub started_at: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunCounters {
    pub cases_executed: u64,
    pub requests_sent: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cases_saved: Option<u64>,
    pub findings_count: u32,
    pub discards_count: u32,
    #[serde(default)]
    pub transport_errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessExitDiagnostic {
    pub step_id: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaseRecord {
    pub artifact_version: u32,
    pub case_id: String,
    pub case_number: u32,
    pub step_results: Vec<StepResultRecord>,
    pub coverage_snapshot_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regression_plan: Option<RegressionPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_exit: Option<ProcessExitDiagnostic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionPlan {
    pub experiment_sha256: String,
    #[serde(default)]
    pub openapi_fingerprints: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fingerprints: Option<SourceFingerprints>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_state: Option<SavedTargetState>,
    #[serde(default)]
    pub variant: Option<crate::mutation::RegressionVariant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example_step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuzz: Option<FuzzCaseRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corpus: Option<crate::mutation::text::CorpusCaseRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_example: Option<crate::experiment::types::JsonExample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub malform: Option<MalformRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envar: Option<EnvarRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envfile: Option<EnvFileRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(alias = "body_flips")]
    pub body_case: Option<BodyCaseRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedTargetState {
    pub case_version: u32,
    pub fingerprints: std::collections::BTreeMap<String, String>,
}

/// SHA-256 by step ID and source path as declared in the experiment.
pub type SourceFingerprints =
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvFileRef {
    pub step_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvarCase {
    Value(usize),
    Spec(String),
    Line { line: usize, sha256: String },
    Unset,
    Catalog(String),
    Flips { count: usize, repeat: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvarRef {
    pub step_id: String,
    pub variable: String,
    pub case: EnvarCase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalformRef {
    pub step_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyCaseRef {
    pub step_id: String,
    #[serde(flatten)]
    pub case: crate::mutation::body::BodyCase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResultRecord {
    pub step_id: String,
    pub outcome: String,
    pub status: Option<u16>,
    pub body_sha256: Option<String>,
    pub extracted_outputs: HashMap<String, serde_json::Value>,
    pub oracle_verdicts: Vec<VerdictRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_reason: Option<crate::adapters::http::transport::TransportReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_phase: Option<crate::adapters::http::transport::FailurePhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_diagnostic: Option<crate::adapters::cli::ProcessDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_failure: Option<crate::adapters::http::transport::ReadinessFailure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<CopyRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopyRecord {
    pub outcome: String,
    pub status: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerdictRecord {
    pub oracle_id: String,
    pub verdict: String,
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_location: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindingRecord {
    pub artifact_version: u32,
    pub finding_id: String,
    pub kind: String,
    pub case_id: String,
    pub step_id: Option<String>,
    pub oracle_id: Option<String>,
    pub verdict: Option<String>,
    pub violation_category: Option<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub occurrence_count: u32,
    pub first_seen_case_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscardRecord {
    pub reason: String,
    pub plan_index: usize,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusEntryRecord {
    pub artifact_version: u32,
    pub sha256: String,
    pub case_id: String,
    pub descriptors: Vec<PartDescriptorRecord>,
    pub replacements: Vec<Option<ReplacementValueRecord>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartDescriptorRecord {
    pub step_id: String,
    pub canonical_selector: String,
    pub input_kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplacementValueRecord {
    pub kind: String,
    pub value: String,
}

impl RunRecord {
    pub fn current_version() -> u32 {
        1
    }

    pub fn new(experiment_name: String, stop_reason: RunStopReason, elapsed_ms: u64) -> Self {
        Self {
            artifact_version: Self::current_version(),
            experiment_name,
            experiment_fingerprint: None,
            openapi_fingerprints: HashMap::new(),
            baseline_case: None,
            cases: Vec::new(),
            discarded_attempts: Vec::new(),
            findings: Vec::new(),
            counters: RunCounters {
                cases_executed: 0,
                requests_sent: 0,
                cases_saved: Some(0),
                findings_count: 0,
                discards_count: 0,
                transport_errors: 0,
            },
            target_state_policy: "best_effort".into(),
            stop_reason: format!("{:?}", stop_reason),
            status: None,
            fuzz: None,
            provenance: RunProvenance {
                tool: "nadir".into(),
                tool_version: env!("CARGO_PKG_VERSION").into(),
                started_at: String::new(),
                elapsed_ms,
            },
        }
    }
}

impl CaseRecord {
    pub const CURRENT_VERSION: u32 = 2;
    pub(crate) const CORPUS_VERSION: u32 = 3;
    pub(crate) const JSON_EXAMPLE_VERSION: u32 = 4;
    pub(crate) const MALFORM_VERSION: u32 = 5;
    pub(crate) const ENVAR_VERSION: u32 = 6;
    pub(crate) const LEGACY_ENVFILE_VERSION: u32 = 7;
    pub(crate) const ENVFILE_VERSION: u32 = 8;
    pub(crate) const LEGACY_BODY_CASE_VERSION: u32 = 9;
    pub(crate) const SOURCE_FINGERPRINTS_VERSION: u32 = 10;
    pub(crate) const TARGET_STATE_VERSION: u32 = 11;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_run_record_round_trip() {
        let mut record =
            RunRecord::new("test-exp".into(), RunStopReason::EnumerationComplete, 1234);
        record.counters.cases_executed = 5;

        let json = serde_json::to_string_pretty(&record).unwrap();
        let parsed: RunRecord = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.artifact_version, 1);
        assert_eq!(parsed.experiment_name, "test-exp");
        assert_eq!(parsed.counters.cases_executed, 5);
    }

    #[test]
    fn test_version_field_present() {
        let record = RunRecord::new("test".into(), RunStopReason::EnumerationComplete, 0);
        let json = serde_json::to_string(&record).unwrap();
        let parsed: RunRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.artifact_version, 1);
        assert_eq!(parsed.experiment_name, "test");
    }

    #[test]
    fn historical_run_record_keeps_its_counters_and_has_no_saved_count() {
        let mut record = serde_json::to_value(
            RunRecord::new("test-exp".into(), RunStopReason::MaxExecsReached, 1234)
        ).unwrap();
        let counters = record["counters"].as_object_mut().unwrap();
        counters.remove("cases_saved");
        counters.insert("cases_executed".into(), serde_json::json!(3));
        counters.insert("requests_sent".into(), serde_json::json!(7));
        let parsed: RunRecord = serde_json::from_value(record.clone()).unwrap();
        assert_eq!(parsed.counters.cases_executed, 3);
        assert_eq!(parsed.counters.requests_sent, 7);
        assert_eq!(parsed.counters.cases_saved, None);
        assert_eq!(serde_json::to_value(parsed).unwrap(), record);
    }

    #[test]
    fn test_case_record_artifact_version() {
        let record = CaseRecord {
            artifact_version: 1,
            case_id: "abc".into(),
            case_number: 0,
            step_results: vec![],
            coverage_snapshot_sha256: None,
            regression_plan: None,
            process_exit: None,
            changes: Vec::new(),
        };
        let json = serde_json::to_string(&record).unwrap();
        let parsed: CaseRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.artifact_version, 1);
    }

    #[test]
    fn backward_compat_deserializes_without_process_exit() {
        let json = serde_json::json!({
            "artifact_version": 2,
            "case_id": "old-case",
            "case_number": 42,
            "step_results": [{
                "step_id": "app",
                "outcome": "completed",
                "status": null,
                "body_sha256": null,
                "extracted_outputs": {},
                "oracle_verdicts": []
            }],
            "coverage_snapshot_sha256": null
        });
        let record: CaseRecord = serde_json::from_value(json).unwrap();
        assert_eq!(record.case_id, "old-case");
        assert_eq!(record.case_number, 42);
        assert!(record.process_exit.is_none(), "missing field defaults to None");
        assert!(record.step_results[0].process_diagnostic.is_none());
        let serialized = serde_json::to_value(record).unwrap();
        assert!(serialized["step_results"][0].get("process_diagnostic").is_none());
    }

    #[test]
    fn process_exit_diagnostic_round_trips() {
        let diag = ProcessExitDiagnostic {
            step_id: "sign".into(),
            exit_code: Some(1),
            signal: None,
        };
        let record = CaseRecord {
            artifact_version: 2,
            case_id: "crashed".into(),
            case_number: 0,
            step_results: vec![],
            coverage_snapshot_sha256: None,
            regression_plan: None,
            process_exit: Some(diag),
            changes: Vec::new(),
        };
        let json = serde_json::to_string(&record).unwrap();
        let parsed: CaseRecord = serde_json::from_str(&json).unwrap();
        let diag = parsed.process_exit.unwrap();
        assert_eq!(diag.step_id, "sign");
        assert_eq!(diag.exit_code, Some(1));
        assert_eq!(diag.signal, None);
    }
}
