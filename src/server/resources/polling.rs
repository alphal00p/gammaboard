//! Successful-response refresh hints. The browser owns activation, visibility,
//! debouncing and failure backoff; it must not override these cadences.
pub(crate) const PERFORMANCE_MS: u64 = 2_000;
pub(crate) const STATUS_MS: u64 = 5_000;
pub(crate) const CHILD_ACTIVITY_MS: u64 = 10_000;

pub(crate) fn task_ms(section: &str, campaign: bool, history: bool) -> u64 {
    if section == "observables" || campaign && (history || section == "diagnostics") {
        30_000
    } else {
        10_000
    }
}
