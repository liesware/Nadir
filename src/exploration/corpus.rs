use std::collections::HashMap;

use crate::exploration::signature::CaseSignature;
use crate::mutation::fuzz::FuzzCase;

pub(crate) const MAX_SIGNATURES: usize = 256;

#[derive(Default)]
pub(crate) struct Corpus {
    entries: Vec<FuzzCase>,
    positions: HashMap<CaseSignature, usize>,
    unsaved: u64,
}

impl Corpus {
    pub(crate) fn observe(&mut self, signature: CaseSignature, case: &FuzzCase) -> bool {
        if let Some(&position) = self.positions.get(&signature) {
            self.entries[position] = case.clone();
            return false;
        }
        if self.positions.len() >= MAX_SIGNATURES {
            self.unsaved += 1;
            return false;
        }
        self.positions.insert(signature, self.entries.len());
        self.entries.push(case.clone());
        true
    }

    pub(crate) fn entries(&self) -> &[FuzzCase] {
        &self.entries
    }

    pub(crate) fn signatures(&self) -> usize {
        self.positions.len()
    }

    pub(crate) fn unsaved(&self) -> u64 {
        self.unsaved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exploration::signature::StepSignature;

    fn signature(status: u16) -> CaseSignature {
        CaseSignature {
            steps: vec![StepSignature {
                step_id: "step".into(),
                outcome: "completed",
                status: Some(status),
                copies: Vec::new(),
                verdicts: Vec::new(),
                error_class: None,
            }],
        }
    }

    fn case(text: &str) -> FuzzCase {
        FuzzCase {
            step_id: "step".into(),
            replacements: vec![("body.text".into(), crate::experiment::types::ReplacementValue::JsonString(text.into()))],
            key_rename: None,
            origins: Vec::new(),
        }
    }

    #[test]
    fn a_corpus_keeps_the_latest_case_of_each_signature_up_to_its_limit() {
        let mut corpus = Corpus::default();
        assert!(corpus.observe(signature(400), &case("a")));
        assert!(!corpus.observe(signature(400), &case("b")));
        assert!(corpus.observe(signature(200), &case("c")));
        assert_eq!(corpus.entries(), [case("b"), case("c")]);
        for status in 0..MAX_SIGNATURES as u16 {
            corpus.observe(signature(1000 + status), &case("x"));
        }
        assert_eq!(corpus.signatures(), MAX_SIGNATURES);
        assert!(corpus.unsaved() > 0);
    }
}
