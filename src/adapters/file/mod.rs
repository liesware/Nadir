pub(crate) mod resolve;

use crate::adapters::files::jsonfile;
use crate::adapters::{AdapterExecution, StepInput, StepProtocol};
use crate::execution::runner::RunError;
use crate::experiment::types::{ReplacementValue, Step};
use crate::inspect::{Control, RequestView, ResponseView};
use crate::observation::StepObservation;

#[derive(Debug, Clone)]
pub struct FileObservation {
    pub written: Vec<String>,
}

impl FileObservation {
    pub(crate) fn label(&self) -> String {
        match self.written.len() {
            1 => "wrote 1 file".into(),
            count => format!("wrote {count} files"),
        }
    }
}

pub(crate) struct FileStepProtocol;

impl StepProtocol for FileStepProtocol {
    fn execute(&mut self, step: &Step, input: StepInput<'_>) -> Result<AdapterExecution, RunError> {
        let Some(target) = step.file() else {
            return Err(RunError::Infrastructure(format!("step '{}' is not a file step", step.id)));
        };
        let Some(directory) = input.target_dir else {
            return Ok(AdapterExecution::input_error("file step: the target is not running in a workdir".into()));
        };
        let changes = match jsonfile::changes(step, input.replacements, input.json_example) {
            Ok(changes) => changes,
            Err(error) => return Ok(AdapterExecution::input_error(format!("json file: {error}"))),
        };
        let mut inspection = input.inspection;
        if let Some(inspection) = inspection.as_mut() {
            let mut lines: Vec<String> = target.writes.iter().map(|(from, to)| format!("write {to} from {from}")).collect();
            for change in &changes {
                lines.extend(change.notes.iter().map(|note| format!("{}: {note}", change.file)));
            }
            let view = RequestView {
                method: String::new(),
                target: String::new(),
                host: String::new(),
                headers: Vec::new(),
                body: None,
                raw: Some(lines.join("\r\n").into_bytes()),
            };
            if inspection.inspector.before_send(step, &view, &inspection.secrets) == Control::Stop {
                return Err(RunError::StoppedByUser);
            }
        }
        let mut written = Vec::new();
        for (from, to) in &target.writes {
            let contents = match changes.iter().find(|change| &change.file == to) {
                Some(change) => change.contents.clone(),
                None => match std::fs::read(target.dir.join(from)) {
                    Ok(bytes) => bytes,
                    Err(error) => return Ok(AdapterExecution::input_error(format!("write {to}: cannot read '{from}': {error}"))),
                },
            };
            let destination = directory.join(to);
            if let Some(parent) = destination.parent() {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    return Ok(AdapterExecution::input_error(format!("write {to}: {error}")));
                }
            }
            if let Err(error) = std::fs::write(&destination, contents) {
                return Ok(AdapterExecution::input_error(format!("write {to}: {error}")));
            }
            written.push(to.clone());
        }
        let observation = FileObservation { written };
        if let Some(inspection) = inspection.as_mut() {
            inspection.inspector.after_send(step, &ResponseView::Process { summary: observation.label() }, &inspection.secrets);
        }
        Ok(AdapterExecution {
            result: Ok(StepObservation::File(observation)),
            requests_sent: 0,
            request_diagnostic: None,
            readiness_failure: None,
            sent: None,
        })
    }

    fn accepts_authorization(&self, _value: &str) -> bool {
        false
    }

    fn baseline_value(&self, step: &Step, selector: &str) -> Option<ReplacementValue> {
        jsonfile::baseline_value(step, selector)
    }

    fn accepts_variant(&self, _step: &Step, selector: &str, _value: &ReplacementValue) -> bool {
        jsonfile::is_file_selector(selector)
    }

    fn contract_fingerprint(&self) -> Option<[u8; 32]> {
        None
    }
}
