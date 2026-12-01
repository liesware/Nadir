use std::time::{Duration, Instant};
use crate::execution::deadline::Deadline;

#[derive(Debug, Clone)]
pub struct RunBudget {
    start: Instant,
    deadline: Deadline,
    max_cases: u16,
    max_execs: Option<u32>,
    cases_executed: u32,
    request_count: u32,
    pub stop_reason: Option<RunStopReason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStopReason {
    EnumerationComplete,
    MaxCasesReached,
    MaxExecsReached,
    DeadlineExpired,
    RestartLimit,
    SetupCheckFailed,
    BaselineIncomplete,
    ProcessExit,
    StoppedByUser,
    TargetRestartFailed,
}

impl RunBudget {
    pub fn new(
        max_cases: u16,
        max_execs: Option<u32>,
        duration: Option<Duration>,
    ) -> Self {
        let start = Instant::now();
        let deadline = Deadline(duration.map(|d| start + d));
        Self {
            start,
            deadline,
            max_cases,
            max_execs,
            cases_executed: 0,
            request_count: 0,
            stop_reason: None,
        }
    }

    pub fn can_start_case(&self) -> bool {
        if self.stop_reason.is_some() {
            return false;
        }
        if self.cases_executed >= self.max_cases as u32 {
            return false;
        }
        !self.deadline.expired()
    }

    pub fn record_case(&mut self) {
        self.cases_executed += 1;
    }

    pub fn record_request(&mut self) {
        self.request_count += 1;
    }

    pub fn remaining_time(&self) -> Option<Duration> {
        self.deadline.remaining()
    }

    pub(crate) fn deadline(&self) -> Deadline {
        self.deadline
    }

    pub fn cases_executed(&self) -> u32 {
        self.cases_executed
    }

    pub fn request_count(&self) -> u32 {
        self.request_count
    }

    pub fn execs_exhausted(&self) -> bool {
        self.max_execs
            .map(|max| self.request_count >= max)
            .unwrap_or(false)
    }

    pub fn stop(&mut self, reason: RunStopReason) {
        self.stop_reason = Some(reason);
    }

    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    pub(crate) fn started_at(&self) -> Instant {
        self.start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reason_prevents_next_case() {
        let mut budget = RunBudget::new(10, None, None);
        assert!(budget.can_start_case());
        budget.stop(RunStopReason::ProcessExit);
        assert!(!budget.can_start_case());
    }

    #[test]
    fn stopped_by_user_prevents_next_case() {
        let mut budget = RunBudget::new(10, None, None);
        assert!(budget.can_start_case());
        budget.stop(RunStopReason::StoppedByUser);
        assert!(!budget.can_start_case());
    }

    #[test]
    fn deadline_expired_prevents_next_case() {
        let budget = RunBudget::new(10, None, Some(Duration::ZERO));
        assert!(!budget.can_start_case());
    }

    #[test]
    fn max_cases_exhausted_alone_does_not_set_stop_reason() {
        let mut budget = RunBudget::new(1, None, None);
        assert!(budget.can_start_case());
        budget.record_case();
        assert!(!budget.can_start_case());
        assert!(budget.stop_reason.is_none());
    }
}
