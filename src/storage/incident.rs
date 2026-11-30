use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::{
    crash_file_name, path_error, probe_directory, remove_file_if_present, write_and_sync,
    DiagnosticArtifact, StorageError, CRASHES_DIR, TRANSPORT_ERRORS_DIR,
};
use crate::artifacts::CaseRecord;
use crate::execution::diagnostic::ExecutionDiagnostic;

const PENDING_PREFIX: &str = ".nadir-pending-";

pub(super) fn prepare_destinations(experiment: &Path) -> Result<(), StorageError> {
    let _lock = publication_lock(experiment)?;
    for folder in [CRASHES_DIR, TRANSPORT_ERRORS_DIR] {
        let directory = incident_directory(experiment, folder)?;
        recover_directory(&directory)?;
        probe_directory(&directory, |temporary, destination| {
            fs::hard_link(temporary, destination)
        })?;
    }
    Ok(())
}

pub(super) fn write_pair(
    experiment: &Path,
    folder: &str,
    record: &CaseRecord,
    diagnostic: &ExecutionDiagnostic<'_>,
) -> Result<PathBuf, StorageError> {
    let _lock = publication_lock(experiment)?;
    let directory = incident_directory(experiment, folder)?;
    let json = serde_json::to_vec_pretty(record)?;
    loop {
        let name = crash_file_name();
        let pair = PendingPair::new(&directory, &name);
        let artifact = DiagnosticArtifact {
            artifact_version: 1,
            case_id: &record.case_id,
            case_record: &name,
            diagnostic,
        };
        let yaml =
            serde_yaml::to_string(&artifact).map_err(|source| StorageError::SerializeYaml {
                path: pair.yaml.clone(),
                source,
            })?;
        match pair.publish(&json, yaml.as_bytes()) {
            Err(StorageError::Path { source, .. })
                if source.kind() == io::ErrorKind::AlreadyExists =>
            {
                continue
            }
            result => return result,
        }
    }
}

fn publication_lock(experiment: &Path) -> Result<File, StorageError> {
    let directory = experiment.join(".nadir");
    fs::create_dir_all(&directory).map_err(|source| path_error("creating", &directory, source))?;
    let path = directory.join("incident-publication.lock");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|source| path_error("opening", &path, source))?;
    file.lock()
        .map_err(|source| path_error("locking", &path, source))?;
    Ok(file)
}

fn incident_directory(experiment: &Path, folder: &str) -> Result<PathBuf, StorageError> {
    let path = experiment.join(folder);
    fs::create_dir_all(&path).map_err(|source| path_error("creating", &path, source))?;
    Ok(path)
}

fn recover_directory(directory: &Path) -> Result<(), StorageError> {
    let read_error = |source| path_error("listing incident directory", directory, source);
    for entry in fs::read_dir(directory).map_err(read_error)? {
        let entry = entry.map_err(read_error)?;
        let name = entry.file_name();
        let Some(name) = name
            .to_str()
            .and_then(|name| name.strip_prefix(PENDING_PREFIX))
            .filter(|name| name.ends_with(".json"))
        else {
            continue;
        };
        if entry.file_type().map_err(read_error)?.is_dir() {
            let pair = PendingPair::new(directory, name);
            pair.recover()
                .map_err(|source| path_error("recovering incident at", &pair.stage, source))?;
        }
    }
    Ok(())
}

struct PendingPair {
    stage: PathBuf,
    json: PathBuf,
    yaml: PathBuf,
}

impl PendingPair {
    fn new(directory: &Path, name: &str) -> Self {
        let json = directory.join(name);
        Self {
            stage: directory.join(format!("{PENDING_PREFIX}{name}")),
            yaml: json.with_extension("yaml"),
            json,
        }
    }

    fn publish(self, json: &[u8], yaml: &[u8]) -> Result<PathBuf, StorageError> {
        fs::create_dir(&self.stage)
            .map_err(|source| path_error("creating", &self.stage, source))?;
        let Err(publication) = self.publish_files(json, yaml) else {
            let _ = self.clean_stage();
            return Ok(self.yaml);
        };
        match self.recover() {
            Ok(()) => Err(publication),
            Err(source) => Err(StorageError::IncidentRecovery {
                path: self.stage,
                publication: Box::new(publication),
                source,
            }),
        }
    }

    fn publish_files(&self, json: &[u8], yaml: &[u8]) -> Result<(), StorageError> {
        let staged_json = self.stage.join("record.json");
        let staged_yaml = self.stage.join("diagnostic.yaml");
        for (path, content) in [(&staged_json, json), (&staged_yaml, yaml)] {
            File::create_new(path)
                .and_then(|file| write_and_sync(file, content))
                .map_err(|source| path_error("staging", path, source))?;
        }
        fs::hard_link(&staged_json, &self.json)
            .map_err(|source| path_error("publishing", &self.json, source))?;
        fs::hard_link(&staged_yaml, &self.yaml)
            .map_err(|source| path_error("publishing", &self.yaml, source))
    }

    fn recover(&self) -> io::Result<()> {
        let staged_json = self.stage.join("record.json");
        let staged_yaml = self.stage.join("diagnostic.yaml");
        if same_file(&staged_json, &self.json)? && !same_file(&staged_yaml, &self.yaml)? {
            remove_file_if_present(&self.json)?;
        }
        self.clean_stage()
    }

    fn clean_stage(&self) -> io::Result<()> {
        remove_file_if_present(&self.stage.join("record.json"))?;
        remove_file_if_present(&self.stage.join("diagnostic.yaml"))?;
        fs::remove_dir(&self.stage)
    }
}

fn same_file(staged: &Path, published: &Path) -> io::Result<bool> {
    fn identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(metadata.is_file().then(|| (metadata.dev(), metadata.ino()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
    let Some(staged) = identity(staged)? else {
        return Ok(false);
    };
    Ok(identity(published)? == Some(staged))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::diagnostic::ExecutionOutcome;

    #[test]
    fn a_failed_second_publication_rolls_back_only_its_json() {
        let directory = super::super::tests::temp_dir();
        fs::create_dir(&directory).unwrap();
        let pair = PendingPair::new(&directory, "collision.json");
        fs::write(&pair.yaml, "existing").unwrap();
        let error = pair.publish(b"case", b"diagnostic").unwrap_err();
        assert!(matches!(
            error, StorageError::Path { path, source, .. }
                if path == directory.join("collision.yaml")
                    && source.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(
            fs::read(directory.join("collision.yaml")).unwrap(),
            b"existing"
        );
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn preflight_recovers_interrupted_pairs_and_preserves_other_files() {
        let experiment = super::super::tests::temp_dir();
        let directory = incident_directory(&experiment, CRASHES_DIR).unwrap();
        let partial = PendingPair::new(&directory, "partial.json");
        let complete = PendingPair::new(&directory, "complete.json");
        let replaced = PendingPair::new(&directory, "replaced.json");
        let cleaning = PendingPair::new(&directory, "cleaning.json");
        for pair in [&partial, &complete, &replaced, &cleaning] {
            fs::create_dir(&pair.stage).unwrap();
            fs::write(pair.stage.join("record.json"), b"case").unwrap();
            fs::write(pair.stage.join("diagnostic.yaml"), b"diagnostic").unwrap();
        }
        fs::hard_link(partial.stage.join("record.json"), &partial.json).unwrap();
        fs::hard_link(complete.stage.join("record.json"), &complete.json).unwrap();
        fs::hard_link(complete.stage.join("diagnostic.yaml"), &complete.yaml).unwrap();
        fs::write(&replaced.json, b"another operation").unwrap();
        fs::hard_link(cleaning.stage.join("record.json"), &cleaning.json).unwrap();
        fs::hard_link(cleaning.stage.join("diagnostic.yaml"), &cleaning.yaml).unwrap();
        fs::remove_file(cleaning.stage.join("record.json")).unwrap();

        prepare_destinations(&experiment).unwrap();
        assert!(!partial.json.exists());
        assert!(!partial.yaml.exists());
        assert_eq!(fs::read(complete.json).unwrap(), b"case");
        assert_eq!(fs::read(complete.yaml).unwrap(), b"diagnostic");
        assert_eq!(fs::read(replaced.json).unwrap(), b"another operation");
        assert_eq!(fs::read(cleaning.json).unwrap(), b"case");
        assert_eq!(fs::read(cleaning.yaml).unwrap(), b"diagnostic");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 5);
        prepare_destinations(&experiment).unwrap();
        fs::remove_dir_all(experiment).unwrap();
    }

    #[test]
    fn concurrent_runs_publish_complete_pairs() {
        let experiment = super::super::tests::temp_dir();
        let paths = std::thread::scope(|scope| {
            let experiment = &experiment;
            let writers: Vec<_> = (0..4)
                .map(|id| {
                    scope.spawn(move || {
                        let record: CaseRecord = serde_json::from_value(serde_json::json!({
                            "artifact_version": 1,
                            "case_id": format!("case-{id}"),
                            "case_number": id,
                            "step_results": []
                        }))
                        .unwrap();
                        let diagnostic = ExecutionDiagnostic {
                            step_id: "step",
                            request: None,
                            outcome: ExecutionOutcome::ProcessExit {
                                exit_code: Some(1),
                                signal: None,
                            },
                        };
                        prepare_destinations(experiment).unwrap();
                        write_pair(experiment, CRASHES_DIR, &record, &diagnostic).unwrap()
                    })
                })
                .collect();
            writers
                .into_iter()
                .map(|writer| writer.join().unwrap())
                .collect::<Vec<_>>()
        });
        for (id, yaml) in paths.iter().enumerate() {
            let evidence: serde_json::Value =
                serde_yaml::from_str(&fs::read_to_string(yaml).unwrap()).unwrap();
            let json = yaml.with_extension("json");
            let record = super::super::load_case_record(&json).unwrap();
            assert_eq!(record.case_id, format!("case-{id}"));
            assert_eq!(evidence["case_id"], record.case_id);
            assert_eq!(
                evidence["case_record"],
                json.file_name().unwrap().to_str().unwrap()
            );
        }
        assert_eq!(
            fs::read_dir(experiment.join(CRASHES_DIR)).unwrap().count(),
            8
        );
        fs::remove_dir_all(experiment).unwrap();
    }
}
