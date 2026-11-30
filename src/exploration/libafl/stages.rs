#[derive(Debug, Clone)]
pub struct CalibrationPolicy {
    pub initial_repeats: usize,
    pub max_repeats: usize,
    pub unstable_threshold: f64,
}

impl Default for CalibrationPolicy {
    fn default() -> Self {
        Self {
            initial_repeats: 8,
            max_repeats: 64,
            unstable_threshold: 0.2,
        }
    }
}

pub fn build_campaign_stages(
    has_coverage: bool,
    calibration: &CalibrationPolicy,
) -> CampaignStages {
    CampaignStages {
        has_coverage,
        calibration: calibration.clone(),
    }
}

pub struct CampaignStages {
    pub has_coverage: bool,
    pub calibration: CalibrationPolicy,
}
