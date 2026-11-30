use crate::execution::runner::CaseResult;

pub struct NadirMapObserver {
    pub snapshot: Vec<u8>,
}

impl NadirMapObserver {
    pub fn new(map_size: usize) -> Self {
        Self {
            snapshot: vec![0u8; map_size],
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        let len = data.len().min(self.snapshot.len());
        self.snapshot[..len].copy_from_slice(&data[..len]);
    }
}

#[derive(Default)]
pub struct CaseResultObserver {
    pub last_result: Option<CaseResult>,
}

impl CaseResultObserver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, result: CaseResult) {
        self.last_result = Some(result);
    }
}
