use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::experiment::types::TargetConfig;

pub(crate) struct Workdir(PathBuf);

impl Workdir {
    pub(crate) fn create(prefix: &str, source: &Path, files: &[(String, String)]) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        let workdir = Self(path);
        for (from, to) in files {
            let destination = workdir.0.join(to);
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(source.join(from), destination)
                .map_err(|error| std::io::Error::new(error.kind(), format!("cannot copy '{from}': {error}")))?;
        }
        Ok(workdir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Workdir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn program_path(program: &str, experiment_dir: &Path) -> String {
    let executable = Path::new(program);
    if program.contains('/') && executable.is_relative() && !experiment_dir.as_os_str().is_empty() {
        let path = experiment_dir.join(executable);
        std::path::absolute(&path).unwrap_or(path).to_string_lossy().into_owned()
    } else {
        program.to_owned()
    }
}

pub(crate) fn target_state_fingerprints(
    target: &TargetConfig,
    directory: &Path,
) -> std::io::Result<Option<BTreeMap<String, String>>> {
    target.workdir_copy.as_ref().map(|files| {
        files.iter()
            .filter(|(_, to)| !target.workdir_program_files.contains(to))
            .map(|(from, to)| {
                fingerprint_file(&directory.join(from))
                    .map(|fingerprint| (to.clone(), fingerprint))
                    .map_err(|error| std::io::Error::new(error.kind(), format!("cannot read '{from}' for '{to}': {error}")))
            })
            .collect()
    }).transpose()
}

pub(crate) fn fingerprint_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_workdir_is_private_holds_its_copies_and_disappears_when_dropped() {
        let source = std::env::temp_dir().join(format!("nadir-workdir-source-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("state.db"), b"original").unwrap();
        let workdir = Workdir::create("nadir-test", &source, &[
            ("state.db".into(), "state.db".into()),
            ("state.db".into(), "nested/renamed.db".into()),
        ]).unwrap();
        let path = workdir.path().to_path_buf();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read(path.join("nested/renamed.db")).unwrap(), b"original");
        std::fs::write(path.join("state.db"), b"changed").unwrap();
        assert_eq!(std::fs::read(source.join("state.db")).unwrap(), b"original");
        drop(workdir);
        assert!(!path.exists());
        let missing = Workdir::create("nadir-test", &source, &[("absent".into(), "absent".into())]);
        assert!(missing.err().unwrap().to_string().contains("cannot copy 'absent'"));
        std::fs::remove_dir_all(&source).unwrap();
    }

    #[test]
    fn a_relative_program_with_a_slash_is_found_next_to_the_experiment() {
        let dir = Path::new("/srv/lab");
        assert_eq!(program_path("./vectis", dir), "/srv/lab/vectis");
        assert_eq!(program_path("bin/tool", dir), "/srv/lab/bin/tool");
        assert_eq!(program_path("python3", dir), "python3");
        assert_eq!(program_path("/usr/bin/env", dir), "/usr/bin/env");
        assert_eq!(program_path("./vectis", Path::new("")), "./vectis");
    }
}
