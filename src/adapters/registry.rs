use std::collections::HashMap;
use std::sync::Arc;

use crate::adapters::http::contract::ResolvedContract;
use crate::adapters::StepProtocol;
use crate::evaluation::case::{FILE_EXPECT_RULE, HTTP_EXPECT_RULE};
use crate::execution::runner::PrepareError;
use crate::experiment::types::{Experiment, ProtocolKind};

pub(crate) type Protocols = HashMap<ProtocolKind, Box<dyn StepProtocol>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Observes {
    Response,
    Process,
    Nothing,
}

pub(crate) struct ProtocolDefinition {
    pub(crate) kind: ProtocolKind,
    pub(crate) name: &'static str,
    pub(crate) observes: Observes,
    pub(crate) uses_openapi: bool,
    pub(crate) runs_processes: bool,
    pub(crate) malform_only: bool,
    pub(crate) tolerates_cut_responses: bool,
    pub(crate) concurrent: bool,
    pub(crate) exposes_request: bool,
    pub(crate) filters_outputs_by_status: bool,
    pub(crate) takes_body_mutator: bool,
    pub(crate) file_mutators: &'static [&'static str],
    pub(crate) expect_mutators: &'static [&'static str],
    pub(crate) expect_rule: &'static str,
}

const HTTP: ProtocolDefinition = ProtocolDefinition {
    kind: ProtocolKind::Http,
    name: "http",
    observes: Observes::Response,
    uses_openapi: true,
    runs_processes: false,
    malform_only: false,
    tolerates_cut_responses: false,
    concurrent: true,
    exposes_request: true,
    filters_outputs_by_status: true,
    takes_body_mutator: true,
    file_mutators: &[],
    expect_mutators: &["json", "http", "body"],
    expect_rule: HTTP_EXPECT_RULE,
};

const HTTP_RAW: ProtocolDefinition = ProtocolDefinition {
    kind: ProtocolKind::HttpRaw,
    name: "http_raw",
    observes: Observes::Response,
    uses_openapi: true,
    runs_processes: false,
    malform_only: true,
    tolerates_cut_responses: true,
    concurrent: false,
    exposes_request: false,
    filters_outputs_by_status: false,
    takes_body_mutator: false,
    file_mutators: &[],
    expect_mutators: &[],
    expect_rule: HTTP_EXPECT_RULE,
};

const CLI: ProtocolDefinition = ProtocolDefinition {
    kind: ProtocolKind::Cli,
    name: "cli",
    observes: Observes::Process,
    uses_openapi: false,
    runs_processes: true,
    malform_only: false,
    tolerates_cut_responses: false,
    concurrent: false,
    exposes_request: false,
    filters_outputs_by_status: false,
    takes_body_mutator: true,
    file_mutators: &["json", "body"],
    expect_mutators: &["json", "body"],
    expect_rule: FILE_EXPECT_RULE,
};

const FILE: ProtocolDefinition = ProtocolDefinition {
    kind: ProtocolKind::File,
    name: "file",
    observes: Observes::Nothing,
    uses_openapi: false,
    runs_processes: false,
    malform_only: false,
    tolerates_cut_responses: false,
    concurrent: false,
    exposes_request: false,
    filters_outputs_by_status: false,
    takes_body_mutator: true,
    file_mutators: &["json", "body"],
    expect_mutators: &[],
    expect_rule: FILE_EXPECT_RULE,
};

const PROTOCOLS: [&ProtocolDefinition; 4] = [&HTTP, &HTTP_RAW, &CLI, &FILE];

impl ProtocolKind {
    pub(crate) fn definition(self) -> &'static ProtocolDefinition {
        match self {
            Self::Http => &HTTP,
            Self::HttpRaw => &HTTP_RAW,
            Self::Cli => &CLI,
            Self::File => &FILE,
        }
    }

    pub(crate) fn resolve_step(
        self,
        raw_step: &crate::config::RawStep,
        context: &crate::experiment::resolve::StepContext<'_>,
    ) -> Result<crate::experiment::types::Step, crate::experiment::resolve::ResolutionError> {
        match self {
            Self::Http | Self::HttpRaw => crate::adapters::http::resolve::resolve_step(raw_step, self, context),
            Self::Cli => crate::adapters::cli::resolve::resolve_step(raw_step, self, context),
            Self::File => crate::adapters::file::resolve::resolve_step(raw_step, self, context),
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        PROTOCOLS.iter().find(|definition| definition.name == name).map(|definition| definition.kind)
    }
}

pub(crate) fn definition_named(name: &str) -> Option<&'static ProtocolDefinition> {
    ProtocolKind::parse(name).map(ProtocolKind::definition)
}

pub(crate) fn names_where(test: impl Fn(&ProtocolDefinition) -> bool, quote: &str) -> String {
    let names: Vec<String> = PROTOCOLS
        .iter()
        .filter(|definition| test(definition))
        .map(|definition| format!("{quote}{}{quote}", definition.name))
        .collect();
    match names.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} or {second}"),
        [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
    }
}

pub(crate) fn open(
    experiment: &Arc<Experiment>,
    contracts: Arc<HashMap<String, ResolvedContract>>,
) -> Result<(Protocols, Option<u16>), PrepareError> {
    let mut protocols = Protocols::new();
    let mut target_port = None;
    let uses = |kind: ProtocolKind| experiment.steps.iter().any(|step| step.protocol == kind);
    if experiment.protocols.http.is_some() || uses(ProtocolKind::Http) || uses(ProtocolKind::HttpRaw) {
        let http = crate::adapters::http::execution::HttpStepProtocol::prepare(experiment, contracts.clone())?;
        target_port = http.target_port();
        protocols.insert(ProtocolKind::Http, Box::new(http));
        if uses(ProtocolKind::HttpRaw) {
            let raw = crate::adapters::http_raw::HttpRawStepProtocol::prepare(experiment, contracts)?;
            protocols.insert(ProtocolKind::HttpRaw, Box::new(raw));
        }
    }
    if experiment.protocols.cli.is_some() || uses(ProtocolKind::Cli) {
        let cli = crate::adapters::cli::CliStepProtocol::prepare(
            experiment.protocols.cli.as_ref().map_or(5000, |cli| cli.timeout_ms),
        );
        protocols.insert(ProtocolKind::Cli, Box::new(cli));
    }
    if uses(ProtocolKind::File) {
        protocols.insert(ProtocolKind::File, Box::new(crate::adapters::file::FileStepProtocol));
    }
    Ok((protocols, target_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_protocol_is_named_once_and_found_by_its_name() {
        for definition in PROTOCOLS {
            assert_eq!(ProtocolKind::parse(definition.name), Some(definition.kind));
            assert_eq!(definition.kind.definition().name, definition.name);
        }
        assert_eq!(ProtocolKind::parse("grpc"), None);
        assert_eq!(names_where(|_| true, "'"), "'http', 'http_raw', 'cli', or 'file'");
        assert_eq!(names_where(|definition| definition.takes_body_mutator, "'"), "'http', 'cli', or 'file'");
        assert_eq!(names_where(|definition| definition.concurrent, ""), "http");
    }
}
