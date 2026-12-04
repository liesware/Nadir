use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::artifacts::{FuzzCaseRef, FuzzRecord, 
    regression_record, CaseRecord, CorpusEntryRecord, FindingRecord, RegressionPlan, RunRecord,
};
use crate::config::ResolvedExperiment;
use crate::evaluation::case::{EvaluatedCase, ExecutedPlan};
use crate::execution::diagnostic::{ExecutionDiagnostic, ExecutionOutcome};
use crate::exploration::EnumerationResult;
use crate::finding::{DedupMap, GroupingKey};

mod incident;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{action} {path}: {source}")]
    Path {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("serializing {path}: {source}")]
    SerializeAt {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("serialization error: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("serializing {path}: {source}")]
    SerializeYaml {
        path: PathBuf,
        source: serde_yaml::Error,
    },
    #[error("{publication}. Could not recover incident at {path}: {source}")]
    IncidentRecovery {
        path: PathBuf,
        publication: Box<StorageError>,
        source: io::Error,
    },
    #[error("{source}. Run publication is pending at {path}")]
    PendingRun {
        path: PathBuf,
        source: Box<StorageError>,
    },
}

pub fn generate_run_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let suffix = (uuid::Uuid::new_v4().as_u128() & 0xff_ffff) as u32;
    let total_days = secs / 86400;
    let mut y = 1970u64;
    let mut d = total_days;
    loop {
        let days_in_year = if is_leap(y) { 366 } else { 365 };
        if d < days_in_year {
            break;
        }
        d -= days_in_year;
        y += 1;
    }
    let month_days = if is_leap(y) {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut m = 0;
    while m < 12 && d >= month_days[m] {
        d -= month_days[m];
        m += 1;
    }
    let month = m + 1;
    let day = d + 1;
    let remaining = secs % 86400;
    let h = remaining / 3600;
    let min = (remaining % 3600) / 60;
    let s = remaining % 60;

    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z-{:06x}",
        y, month, day, h, min, s, suffix
    )
}

#[allow(clippy::manual_is_multiple_of)]
fn is_leap(y: u64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub(crate) struct RunDirectory {
    id: String,
    path: PathBuf,
    final_path: PathBuf,
    published: bool,
}

pub(crate) struct WrittenRun {
    pub record: RunRecord,
    pub run_file: PathBuf,
    case_paths: Vec<PathBuf>,
}

impl WrittenRun {
    pub fn case_path(&self, number: u32) -> Option<&Path> {
        self.case_paths.get(number as usize).map(PathBuf::as_path)
    }
}

impl RunDirectory {
    pub fn reserve(experiment_directory: &Path) -> Result<Self, StorageError> {
        let root = experiment_directory.join(".nadir/runs");
        fs::create_dir_all(&root).map_err(|source| path_error("creating", &root, source))?;
        loop {
            let id = generate_run_id();
            let path = root.join(format!(".pending-{id}"));
            let final_path = root.join(&id);
            match fs::create_dir(&path) {
                Ok(()) => {
                    let reserved = Self { id, path, final_path, published: false };
                    if reserved.final_path.try_exists()
                        .map_err(|source| path_error("checking", &reserved.final_path, source))?
                    {
                        continue;
                    }
                    let cases = reserved.path.join("cases");
                    fs::create_dir(&cases)
                        .map_err(|source| path_error("creating", &cases, source))?;
                    probe_directory(&reserved.path, |temporary, destination| fs::rename(temporary, destination))?;
                    probe_directory(&cases, |temporary, destination| fs::rename(temporary, destination))?;
                    incident::prepare_destinations(experiment_directory)?;
                    return Ok(reserved);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(source) => return Err(path_error("creating", &path, source)),
            }
        }
    }

    pub fn write(
        mut self,
        configuration: &ResolvedExperiment,
        result: &EnumerationResult,
        diagnostic_secrets: &[String],
        transport_errors: u64,
        elapsed: Duration,
    ) -> Result<WrittenRun, StorageError> {
        let mut record = RunRecord::new(
            configuration.experiment.name.clone(),
            result.stop_reason.clone(),
            elapsed.as_millis() as u64,
        );
        record.provenance.started_at = self.id.split('-').next().unwrap_or_default().into();
        record.experiment_fingerprint = Some(configuration.sha256.clone());
        if let Some(target) = &configuration.experiment.target {
            record.target_state_policy = target.state_policy().into();
        }
        record.openapi_fingerprints = configuration
            .openapi_fingerprints
            .clone()
            .into_iter()
            .collect();
        record.status = Some(result.status());
        record.fuzz = result.fuzz.as_ref().map(|summary| FuzzRecord {
            seed: summary.seed,
            executed: summary.executed,
            kept: summary.kept,
            incomplete: summary.incomplete,
            responses: summary.responses.clone(),
            signatures: summary.signatures,
            corpus: summary.corpus,
            derived: summary.derived,
            unsaved_signatures: summary.unsaved_signatures,
        });
        record.findings = finding_records(&result.findings);
        record.counters.cases_executed = result.totals.cases_executed;
        record.counters.requests_sent = result.totals.requests_sent;
        record.counters.findings_count = result.findings.len() as u32;
        record.counters.transport_errors = transport_errors;
        let mut case_paths = Vec::new();
        for (index, evaluated) in result.saved_cases().enumerate() {
            let case = case_record(configuration, evaluated, index as u32, diagnostic_secrets);
            write_case_record(&self.path, &case).map_err(|error| {
                if case_paths.is_empty() { error } else { self.pending_error(error) }
            })?;
            case_paths.push(case_record_path(&self.final_path, case.case_number));
            if index == 0 {
                record.baseline_case = Some(case);
            } else {
                record.cases.push(case);
            }
        }
        record.counters.cases_saved = Some(case_paths.len() as u64);
        write_json(&self.path.join("run.json"), &record)
            .map_err(|error| if case_paths.is_empty() { error } else { self.pending_error(error) })?;
        fs::rename(&self.path, &self.final_path).map_err(|source| {
            self.pending_error(path_error("publishing", &self.final_path, source))
        })?;
        self.published = true;
        Ok(WrittenRun {
            record,
            run_file: self.final_path.join("run.json"),
            case_paths,
        })
    }

    fn pending_error(&self, source: StorageError) -> StorageError {
        StorageError::PendingRun { path: self.path.clone(), source: Box::new(source) }
    }
}

impl Drop for RunDirectory {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let _ = fs::remove_dir(self.path.join("cases"));
        let _ = fs::remove_dir(&self.path);
    }
}

fn finding_records(findings: &DedupMap) -> Vec<FindingRecord> {
    let mut records: Vec<_> = findings
        .groups()
        .map(|group| {
            let occurrence = &group.first_occurrence;
            let (oracle_id, violation_category) = match &group.key {
                GroupingKey::OracleFailure {
                    oracle_id,
                    violation_category,
                    ..
                } => (oracle_id, violation_category),
                GroupingKey::ProcessExit {
                    exit_code, signal, ..
                } => {
                    return FindingRecord {
                        artifact_version: RunRecord::current_version(),
                        finding_id: String::new(),
                        kind: "process_exit".into(),
                        case_id: occurrence.case_id.clone(),
                        step_id: Some(occurrence.step_id.clone()),
                        oracle_id: None,
                        verdict: None,
                        violation_category: None,
                        exit_code: *exit_code,
                        signal: *signal,
                        occurrence_count: group.occurrence_count,
                        first_seen_case_id: occurrence.case_id.clone(),
                    }
                }
            };
            FindingRecord {
                artifact_version: RunRecord::current_version(),
                finding_id: String::new(),
                kind: "oracle_failure".into(),
                case_id: occurrence.case_id.clone(),
                step_id: Some(occurrence.step_id.clone()),
                oracle_id: Some(oracle_id.clone()),
                verdict: Some("fail".into()),
                violation_category: Some(violation_category.clone()),
                exit_code: None,
                signal: None,
                occurrence_count: group.occurrence_count,
                first_seen_case_id: occurrence.case_id.clone(),
            }
        })
        .collect();
    records.sort_by(|first, second| {
        (&first.step_id, &first.oracle_id, &first.violation_category).cmp(&(
            &second.step_id,
            &second.oracle_id,
            &second.violation_category,
        ))
    });
    for (index, record) in records.iter_mut().enumerate() {
        record.finding_id = format!("{index:04}");
    }
    records
}

pub(crate) fn case_record(
    configuration: &ResolvedExperiment,
    evaluated: &EvaluatedCase,
    number: u32,
    diagnostic_secrets: &[String],
) -> CaseRecord {
    let mut case = regression_record(&configuration.experiment, evaluated, number, diagnostic_secrets);
    let mut plan = RegressionPlan {
        experiment_sha256: configuration.sha256.clone(),
        openapi_fingerprints: configuration.openapi_fingerprints.clone(),
        source_fingerprints: None,
        target_state: None,
        variant: None,
        example_id: None,
        example_step_id: None,
        fuzz: None,
        corpus: None,
        json_example: None,
        malform: None,
        envar: None,
        envfile: None,
        body_case: None,
    };
    match &evaluated.plan {
        ExecutedPlan::Baseline => {}
        ExecutedPlan::Variant { replay, .. } => plan.variant = replay.clone(),
        ExecutedPlan::Example { example_id, step_id, json_example, .. } => {
            plan.example_id = Some(example_id.clone());
            plan.example_step_id = Some(step_id.clone());
            plan.json_example = json_example.clone();
        }
        ExecutedPlan::Fuzz { step_id, replacements, origins, seed, iteration, generator, max_fields, key_expectation, json_example } => {
            plan.source_fingerprints = Some(configuration.mutation_sources.fuzz.clone());
            let derived = *generator == crate::mutation::fuzz::GeneratorVersion::Derived.number();
            plan.fuzz = Some(FuzzCaseRef {
                seed: *seed,
                iteration: *iteration,
                generator: *generator,
                max_fields: *max_fields,
                case: derived.then(|| crate::mutation::fuzz::FuzzCase::from_parts(
                    step_id.clone(),
                    replacements.clone(),
                    origins.clone(),
                    json_example.clone(),
                    key_expectation.as_ref().map(|(_, status)| *status),
                )),
            });
        }
        ExecutedPlan::Corpus(reference) => plan.corpus = Some(reference.clone()),
        ExecutedPlan::Envar { step_id, variable, case, .. } => {
            plan.envar = Some(crate::artifacts::EnvarRef {
                step_id: step_id.clone(),
                variable: variable.clone(),
                case: case.clone(),
            });
        }
        ExecutedPlan::EnvFile { step_id, name, file, base_sha256 } => {
            plan.envfile = Some(crate::artifacts::EnvFileRef {
                step_id: step_id.clone(),
                name: name.clone(),
                file: Some(file.clone()),
                base_sha256: Some(base_sha256.clone()),
            });
        }
        ExecutedPlan::Malform { step_id, malformation } => {
            plan.malform = Some(crate::artifacts::MalformRef {
                step_id: step_id.clone(),
                name: malformation.name().into(),
            });
        }
        ExecutedPlan::BodyCase { step_id, case } => {
            plan.source_fingerprints = Some(configuration.mutation_sources.body(step_id));
            plan.body_case = Some(crate::artifacts::BodyCaseRef { step_id: step_id.clone(), case: *case });
        }
    }
    if !matches!(&evaluated.plan, ExecutedPlan::Variant { replay: None, .. }) {
        if let Some(fingerprints) = &configuration.target_state {
            plan.target_state = Some(crate::artifacts::SavedTargetState {
                case_version: case.artifact_version,
                fingerprints: fingerprints.clone(),
            });
            case.artifact_version = CaseRecord::TARGET_STATE_VERSION;
        }
        case.regression_plan = Some(plan);
    }
    case
}

pub const CRASHES_DIR: &str = "artifacts/crashes";
pub const TRANSPORT_ERRORS_DIR: &str = "artifacts/transport-errors";

#[derive(serde::Serialize)]
struct DiagnosticArtifact<'a> {
    artifact_version: u32,
    case_id: &'a str,
    case_record: &'a str,
    #[serde(flatten)]
    diagnostic: &'a ExecutionDiagnostic<'a>,
}

pub(crate) fn write_crash_record(
    experiment_directory: &Path,
    record: &CaseRecord,
) -> Result<PathBuf, StorageError> {
    let directory = experiment_directory.join(CRASHES_DIR);
    fs::create_dir_all(&directory).map_err(|source| path_error("creating", &directory, source))?;
    let json = serde_json::to_vec_pretty(record)?;
    loop {
        let path = directory.join(crash_file_name());
        let yaml = path.with_extension("yaml");
        if yaml.try_exists().map_err(|source| path_error("checking", &yaml, source))? {
            continue;
        }
        match publish_file(&path, &json, |temporary| fs::hard_link(temporary, &path)) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(path_error("publishing", &path, source)),
        }
    }
}

pub(crate) fn write_execution_diagnostic(
    experiment_directory: &Path,
    record: &CaseRecord,
    diagnostic: &ExecutionDiagnostic<'_>,
) -> Result<PathBuf, StorageError> {
    let mut evidence = record.clone();
    evidence.regression_plan = None;
    let folder = match diagnostic.outcome {
        ExecutionOutcome::ProcessExit { .. } => CRASHES_DIR,
        ExecutionOutcome::TransportError { .. } => TRANSPORT_ERRORS_DIR,
    };
    incident::write_pair(experiment_directory, folder, &evidence, diagnostic)
}

fn crash_file_name() -> String {
    let suffix = (uuid::Uuid::new_v4().as_u128() & 0xff_ffff) as u32;
    let now = jiff::ZonedDateTime::now();
    format!("{}-{suffix:06x}.json", now.strftime("%d-%m-%Y-%H%M%S"))
}

fn path_error(action: &'static str, path: &Path, source: std::io::Error) -> StorageError {
    StorageError::Path {
        action,
        path: path.to_owned(),
        source,
    }
}

fn case_record_path(run_dir: &Path, number: u32) -> PathBuf {
    run_dir
        .join("cases")
        .join(format!("{number:04}.json"))
}

fn write_case_record(run_dir: &Path, record: &CaseRecord) -> Result<(), StorageError> {
    write_json(&case_record_path(run_dir, record.case_number), record)
}

fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<(), StorageError> {
    let json = serde_json::to_vec_pretty(value).map_err(|source| StorageError::SerializeAt {
        path: path.to_owned(),
        source,
    })?;
    publish_file(path, &json, |temporary| fs::rename(temporary, path))
        .map_err(|source| path_error("writing", path, source))
}

fn publish_file(
    path: &Path,
    bytes: &[u8],
    publish: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
    let result = write_and_sync(file, bytes).and_then(|()| publish(&temporary));
    let cleanup = remove_file_if_present(&temporary);
    result.and(cleanup)
}

fn write_and_sync(mut file: fs::File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_all()
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn probe_directory(
    directory: &Path,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<(), StorageError> {
    let path = directory.join(format!(".nadir-probe-{}", uuid::Uuid::new_v4()));
    publish_file(&path, b"nadir", |temporary| publish(temporary, &path))
        .map_err(|source| path_error("checking write access at", &path, source))?;
    fs::remove_file(&path).map_err(|source| path_error("removing write probe", &path, source))
}

pub fn write_finding_record(
    run_dir: &Path,
    index: usize,
    record: &FindingRecord,
) -> Result<(), StorageError> {
    let findings_dir = run_dir.join("findings");
    fs::create_dir_all(&findings_dir)?;
    let filename = format!("{:04}.json", index);
    let path = findings_dir.join(&filename);
    let json = serde_json::to_string_pretty(record)?;
    fs::write(&path, json)?;
    Ok(())
}

pub fn write_corpus_entry(run_dir: &Path, entry: &CorpusEntryRecord) -> Result<(), StorageError> {
    let corpus_dir = run_dir.join("corpus");
    fs::create_dir_all(&corpus_dir)?;
    let filename = format!("{}.json", entry.sha256);
    let path = corpus_dir.join(&filename);
    let json = serde_json::to_string_pretty(entry)?;
    fs::write(&path, json)?;
    Ok(())
}

pub fn load_case_record(path: &Path) -> Result<CaseRecord, StorageError> {
    let json = fs::read_to_string(path)?;
    let record: CaseRecord = serde_json::from_str(&json)?;
    Ok(record)
}

pub fn load_finding_record(path: &Path) -> Result<FindingRecord, StorageError> {
    let json = fs::read_to_string(path)?;
    let record: FindingRecord = serde_json::from_str(&json)?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("nadir_storage_{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn test_run_id_format() {
        let id = generate_run_id();
        assert!(id.contains('T'), "missing T separator: {}", id);
        assert!(id.contains('Z'), "missing Z: {}", id);
        assert!(id.contains('-'), "missing dash: {}", id);
        assert!(
            id.len() >= 20 && id.len() <= 24,
            "unexpected length: {} ({})",
            id.len(),
            id
        );
    }

    #[test]
    fn test_write_and_read_case() {
        let dir = temp_dir();
        fs::create_dir_all(dir.join("cases")).unwrap();

        let record = CaseRecord {
            artifact_version: 1,
            case_id: "test-case".into(),
            case_number: 0,
            step_results: vec![],
            coverage_snapshot_sha256: None,
            regression_plan: None,
            process_exit: None,
            changes: Vec::new(),
        };

        write_case_record(&dir, &record).unwrap();
        let path = dir.join("cases/0000.json");
        assert!(path.exists());

        let loaded = load_case_record(&path).unwrap();
        assert_eq!(loaded.case_id, "test-case");
        assert_eq!(loaded.case_number, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_publication_preserves_pending_evidence_after_each_failure() {
        use crate::execution::runner::WorkflowRunner;
        use crate::exploration::{enumerate::run_enumeration, RunBudget};

        let directory = temp_dir();
        fs::create_dir(&directory).unwrap();
        let experiment = directory.join("experiment.yaml");
        fs::write(&experiment, r#"
version: 1
experiment:
  name: publication
  max_cases: 2
  protocols: {}
  steps:
    - id: command
      protocol: cli
      command: [/bin/true]
      env: {TEST: base}
      cases:
        mutators:
          - {use: envar, variables: [TEST], values: [variant]}
"#).unwrap();
        let configuration = crate::config::load_resolved(&experiment).unwrap();
        let mut runner = WorkflowRunner::from_resolved(&configuration).unwrap();
        let result = run_enumeration(
            &mut runner,
            &configuration.experiment,
            &mut RunBudget::new(2, None, None),
        ).unwrap();

        for failed_path in ["cases/0001.json", "run.json", "."] {
            let reserved = RunDirectory::reserve(&directory).unwrap();
            let pending = reserved.path.clone();
            let published = reserved.final_path.clone();
            let obstruction = if failed_path == "." {
                fs::write(&published, b"existing destination").unwrap();
                published.clone()
            } else {
                let obstruction = pending.join(failed_path);
                fs::create_dir(&obstruction).unwrap();
                obstruction
            };
            let error = reserved.write(&configuration, &result, &[], 0, Duration::ZERO)
                .err().expect("publication should fail");
            assert!(matches!(error, StorageError::PendingRun { ref path, .. } if *path == pending));
            assert!(pending.join("cases/0000.json").is_file());
            assert!(pending.file_name().unwrap().to_string_lossy().starts_with(".pending-"));
            assert!(!published.is_dir());
            if failed_path == "." {
                assert_eq!(fs::read(&obstruction).unwrap(), b"existing destination");
                assert!(pending.join("run.json").is_file());
                assert!(pending.join("cases/0001.json").is_file());
            } else {
                assert!(!pending.join("run.json").is_file());
            }
        }

        let unused = RunDirectory::reserve(&directory).unwrap();
        let empty_path = unused.path.clone();
        drop(unused);
        assert!(!empty_path.exists());

        let reserved = RunDirectory::reserve(&directory).unwrap();
        let pending = reserved.path.clone();
        let published = reserved.final_path.clone();
        assert!(!published.exists());
        let written = reserved.write(&configuration, &result, &[], 0, Duration::ZERO).unwrap();
        assert!(!pending.exists());
        assert_eq!(written.run_file, published.join("run.json"));
        assert!(written.run_file.is_file());
        for number in [0, 1] {
            let path = written.case_path(number).unwrap();
            assert_eq!(path, case_record_path(&published, number));
            assert_eq!(load_case_record(path).unwrap().case_number, number);
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_failed_publish_reports_the_destination_and_removes_temporary_data() {
        let directory =
            std::env::temp_dir().join(format!("nadir-storage-{}", uuid::Uuid::new_v4()));
        let destination = directory.join("run.json");
        fs::create_dir_all(&destination).unwrap();
        let error = write_json(&destination, &serde_json::json!({"status": "passed"})).unwrap_err();
        assert!(matches!(error, StorageError::Path { path, .. } if path == destination));
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn publish_collision_preserves_the_old_file_and_removes_the_temporary() {
        let directory = temp_dir();
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("case.yaml");
        fs::write(&path, b"old").unwrap();
        let error = publish_file(&path, b"new", |temporary| {
            assert_eq!(fs::read(&path)?, b"old");
            assert_eq!(fs::read(temporary)?, b"new");
            fs::hard_link(temporary, &path)
        }).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_failed_atomic_publication_leaves_no_visible_artifact() {
        let directory = temp_dir();
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("case.yaml");
        let result = publish_file(&path, b"complete", |temporary| {
            assert!(!path.exists());
            assert_eq!(fs::read(temporary)?, b"complete");
            Err(io::Error::other("publication interrupted"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn crash_files_are_named_by_local_time_and_never_collide() {
        let name = crash_file_name();
        let bytes = name.as_bytes();
        assert_eq!(name.len(), "27-11-2026-184512-a3f9c1.json".len(), "{name}");
        for (index, byte) in bytes.iter().enumerate() {
            match index {
                2 | 5 | 10 | 17 => assert_eq!(*byte, b'-', "{name}"),
                0..=16 => assert!(byte.is_ascii_digit(), "{name}"),
                18..=23 => assert!(byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase(), "{name}"),
                _ => {}
            }
        }
        assert!(name.ends_with(".json"));

        let root = temp_dir();
        let dir = root.join(uuid::Uuid::new_v4().to_string());
        let record: CaseRecord = serde_json::from_value(serde_json::json!({
            "artifact_version": 1, "case_id": "c", "case_number": 3,
            "step_results": [], "coverage_snapshot_sha256": null,
            "process_exit": null
        })).unwrap();
        let first = write_crash_record(&dir, &record).unwrap();
        let second = write_crash_record(&dir, &record).unwrap();
        assert_ne!(first, second);
        assert!(first.starts_with(dir.join(CRASHES_DIR)));
        assert_eq!(load_case_record(&first).unwrap().case_number, 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_case_numbering() {
        assert_eq!(format!("{:04}.json", 0u32), "0000.json");
        assert_eq!(format!("{:04}.json", 5u32), "0005.json");
        assert_eq!(format!("{:04}.json", 9999u32), "9999.json");
    }
}
