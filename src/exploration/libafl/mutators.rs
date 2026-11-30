use crate::mutation::PartDescriptor;

pub struct MutationConfig {
    pub has_coverage: bool,
    pub dictionary: Vec<Vec<u8>>,
}

pub fn build_mutation_stack(
    descriptors: &[PartDescriptor],
    config: &MutationConfig,
) -> MutationStack {
    MutationStack {
        descriptor_count: descriptors.len(),
        has_coverage: config.has_coverage,
        dictionary_size: config.dictionary.len(),
    }
}

pub struct MutationStack {
    pub descriptor_count: usize,
    pub has_coverage: bool,
    pub dictionary_size: usize,
}

pub fn validate_mapped_composition() -> Result<(), MutationSetupError> {
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum MutationSetupError {
    #[error("mutation setup failed: {0}")]
    SetupFailed(String),
}
