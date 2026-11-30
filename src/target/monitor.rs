use crate::target::supervisor::ProcessStatus;

pub trait ProcessMonitor {
    fn status(&mut self) -> ProcessStatus;
}
