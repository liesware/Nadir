pub enum SchedulerMode {
    Queue,
    WeightedWithMinimizer,
}

pub fn select_scheduler_mode(has_coverage: bool) -> SchedulerMode {
    if has_coverage {
        SchedulerMode::WeightedWithMinimizer
    } else {
        SchedulerMode::Queue
    }
}
