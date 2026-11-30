pub mod launch;
pub mod monitor;
pub mod supervisor;
pub(crate) mod process;

pub use launch::{launch, LaunchError, RunningTarget};
pub use monitor::ProcessMonitor;
pub use supervisor::{ManagedTarget, ProcessStatus, StartupError, StopError};

use crate::target::supervisor::ProcessStatus as Ps;

impl ProcessMonitor for ManagedTarget {
    fn status(&mut self) -> Ps {
        self.is_running()
    }
}
