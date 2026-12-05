//! Window-boundary scheduling decisions from accepted evaluator work.
//!
//! This state is advisory and deliberately not checkpointed. Recovery starts
//! conservatively; queue IDs fence results from before a newly observed window.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrainingScheduling {
    #[default]
    Auto,
    #[serde(rename = "uniform", alias = "regular")]
    Regular,
    Guided,
}

#[derive(Default)]
pub(crate) struct TrainingSchedule {
    windows: VecDeque<Window>,
    guided: bool,
    current_guided: bool,
    high_windows: usize,
    guided_windows: usize,
    probe_remaining: usize,
    probe_low: bool,
    signature: Option<(usize, usize)>,
    warmup: bool,
    last_result: Option<i64>,
}

struct Window {
    after: i64,
    samples: usize,
    generated: usize,
    observed: usize,
    workers: usize,
    valid: bool,
    guided: bool,
    probing: bool,
    work: BTreeMap<String, f64>,
}

impl TrainingSchedule {
    pub fn current_is_guided(&self) -> bool {
        self.current_guided
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn begin_draw(
        &mut self,
        after: Option<i64>,
        samples: usize,
        remaining: Option<usize>,
        workers: usize,
        mode: TrainingScheduling,
    ) -> bool {
        let Some(remaining) = remaining else {
            self.reset();
            return false;
        };
        // Continuations of a partially generated window keep the same policy.
        if let Some(window) = self.windows.back_mut()
            && window.samples.saturating_sub(window.generated) == remaining
            && window.generated < window.samples
        {
            window.generated += samples;
            window.valid &= window.workers == workers;
            self.current_guided = window.guided;
            return self.current_guided;
        }
        if let Some(window) = self.windows.back_mut()
            && window.generated < window.samples
        {
            window.valid = false;
            window.samples = window.generated;
        }
        let signature = (remaining, workers);
        if self.signature != Some(signature) {
            self.signature = Some(signature);
            self.guided = false;
            self.high_windows = 0;
            self.guided_windows = 0;
            self.probe_remaining = 0;
            self.warmup = true;
        }
        let probing = self.guided && self.probe_remaining > 0;
        self.current_guided = match mode {
            TrainingScheduling::Regular => false,
            TrainingScheduling::Guided => true,
            TrainingScheduling::Auto => self.guided && !probing,
        };
        // A sampler may pipeline many windows without waiting for feedback.
        // Bound advisory memory independently of its queue/checkpoint budget.
        if self.windows.len() == 64 {
            self.windows.pop_front();
        }
        self.windows.push_back(Window {
            after: after.unwrap_or(0),
            samples: remaining,
            generated: samples,
            observed: 0,
            workers,
            valid: workers > 1 && mode == TrainingScheduling::Auto,
            guided: self.current_guided,
            probing,
            work: BTreeMap::new(),
        });
        self.current_guided
    }

    pub fn observe(
        &mut self,
        id: i64,
        samples: usize,
        worker: Option<&str>,
        milliseconds: Option<f64>,
        workers: usize,
        minimum_useful_ms: f64,
    ) {
        if self.last_result.is_some_and(|previous| id <= previous) {
            return;
        }
        self.last_result = Some(id);
        // Discard abandoned/short windows only once a later window's work arrives.
        while self.windows.len() > 1 && id > self.windows[1].after {
            self.windows.pop_front();
        }
        let Some(window) = self.windows.front_mut() else {
            return;
        };
        if id <= window.after {
            return;
        }
        window.observed = window.observed.saturating_add(samples);
        window.valid &= workers == window.workers;
        if window.valid {
            match (worker, milliseconds) {
                (Some(worker), Some(ms)) if ms.is_finite() && ms >= 0.0 => {
                    if let Some(total) = window.work.get_mut(worker) {
                        *total += ms;
                    } else if window.work.len() < window.workers {
                        window.work.insert(worker.to_owned(), ms);
                    } else {
                        window.valid = false;
                    }
                }
                _ => window.valid = false,
            }
        }
        if window.observed < window.samples {
            return;
        }
        let window = self.windows.pop_front().unwrap();
        if !window.valid
            || window.observed != window.samples
            || window.generated != window.samples
            || window.work.len() > window.workers
            || self.signature != Some((window.samples, window.workers))
        {
            self.high_windows = 0;
            return;
        }
        if self.warmup {
            self.warmup = false;
            return;
        }
        let average = window.work.values().sum::<f64>() / window.workers as f64;
        let maximum = window.work.values().copied().fold(0.0, f64::max);
        if !average.is_finite() || !maximum.is_finite() {
            self.high_windows = 0;
            return;
        }
        let loss = maximum - average;
        // At least two useful pieces per worker. Keep the absolute noise guard
        // independent of the user-selected floor (including a disabled floor).
        let minimum_work = 2.0 * minimum_useful_ms;
        let high = average >= minimum_work && loss >= 5.0 && maximum > average * 1.10;
        let low = average < minimum_work || loss < 5.0 || maximum < average * 1.05;
        if window.guided {
            self.guided_windows += 1;
            if self.guided_windows >= 12 && self.probe_remaining == 0 {
                self.probe_remaining = 2;
                self.probe_low = true;
            }
        } else if window.probing {
            self.probe_low &= low;
            self.probe_remaining = self.probe_remaining.saturating_sub(1);
            if self.probe_remaining == 0 {
                self.guided = !self.probe_low;
                self.guided_windows = 0;
                self.high_windows = 0;
            }
        } else {
            self.high_windows = if high { self.high_windows + 1 } else { 0 };
            if self.high_windows >= 3 {
                self.guided = true;
                self.guided_windows = 0;
            }
        }
    }
}

pub(crate) fn guided_packet_size(
    remaining: usize,
    workers: usize,
    cap: usize,
    floor: usize,
) -> usize {
    remaining
        .div_ceil(workers.max(1).saturating_mul(2))
        .max(floor.max(1))
        .min(cap.max(1))
        .min(remaining.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(s: &mut TrainingSchedule, id: &mut i64, times: [f64; 2]) -> bool {
        let guided = s.begin_draw(Some(*id), 1000, Some(1000), 2, TrainingScheduling::Auto);
        for (worker, ms) in times.into_iter().enumerate() {
            *id += 1;
            s.observe(*id, 500, Some(&worker.to_string()), Some(ms), 2, 2.0);
        }
        guided
    }

    #[test]
    fn enters_after_warmup_and_three_unbalanced_windows_and_probes_before_returning() {
        let mut s = TrainingSchedule::default();
        let mut id = 0;
        for _ in 0..4 {
            assert!(!window(&mut s, &mut id, [10.0, 40.0]));
        }
        // Good balance under guided is its intended effect, not a return trigger.
        for _ in 0..12 {
            assert!(window(&mut s, &mut id, [25.0, 25.0]));
        }
        for _ in 0..2 {
            assert!(!window(&mut s, &mut id, [25.0, 25.0]));
        }
        assert!(!window(&mut s, &mut id, [25.0, 25.0]));
    }

    #[test]
    fn uniform_or_tiny_work_stays_regular_and_bad_probes_keep_guided() {
        let mut s = TrainingSchedule::default();
        let mut id = 0;
        for _ in 0..30 {
            assert!(!window(&mut s, &mut id, [1.0, 3.0]));
        }
        for _ in 0..30 {
            assert!(!window(&mut s, &mut id, [100.0, 100.0]));
        }
        for _ in 0..3 {
            assert!(!window(&mut s, &mut id, [10.0, 40.0]));
        }
        for _ in 0..12 {
            assert!(window(&mut s, &mut id, [25.0, 25.0]));
        }
        for _ in 0..2 {
            assert!(!window(&mut s, &mut id, [10.0, 40.0]));
        }
        assert!(window(&mut s, &mut id, [25.0, 25.0]));
    }

    #[test]
    fn partial_draws_old_results_duplicates_and_fleet_changes_are_safe() {
        let mut s = TrainingSchedule::default();
        s.begin_draw(Some(10), 400, Some(1000), 2, TrainingScheduling::Auto);
        s.observe(9, 600, Some("old"), Some(1000.0), 2, 2.0);
        s.observe(11, 400, Some("a"), Some(40.0), 2, 2.0);
        s.observe(11, 400, Some("a"), Some(40.0), 2, 2.0);
        s.begin_draw(Some(11), 600, Some(600), 2, TrainingScheduling::Auto);
        s.observe(12, 600, Some("b"), Some(10.0), 2, 2.0);
        assert!(s.windows.is_empty());
        let mut id = 12;
        for _ in 0..3 {
            assert!(!window(&mut s, &mut id, [10.0, 40.0]));
        }
        assert!(s.guided);
        assert!(!s.begin_draw(Some(id), 1000, Some(1000), 3, TrainingScheduling::Auto));
        s.observe(id + 1, 1000, None, Some(f64::NAN), 3, 2.0);
        assert!(!s.begin_draw(Some(id + 1), 1000, None, 3, TrainingScheduling::Guided));
    }

    #[test]
    fn guided_preserves_caps_floor_and_remainders() {
        assert_eq!(guided_packet_size(1000, 8, 4096, 2), 63);
        assert_eq!(guided_packet_size(1000, 8, 32, 100), 32);
        assert_eq!(guided_packet_size(3, 8, 4096, 16), 3);
        let mut remaining = 1000;
        let mut previous = usize::MAX;
        while remaining > 0 {
            let size = guided_packet_size(remaining, 8, 4096, 2);
            assert!(size > 0 && size <= previous && size <= remaining);
            remaining -= size;
            previous = size;
        }
    }

    #[test]
    fn selector_requires_two_useful_pieces_at_the_configured_time_scale() {
        for (floor, expected_guided) in [(2.0, true), (20.0, false), (0.0, true)] {
            let mut schedule = TrainingSchedule::default();
            let mut id = 0;
            for _ in 0..4 {
                assert!(!schedule.begin_draw(
                    Some(id),
                    1000,
                    Some(1000),
                    2,
                    TrainingScheduling::Auto
                ));
                id += 1;
                schedule.observe(id, 500, Some("a"), Some(10.0), 2, floor);
                id += 1;
                schedule.observe(id, 500, Some("b"), Some(40.0), 2, floor);
            }
            assert_eq!(
                schedule.begin_draw(Some(id), 1000, Some(1000), 2, TrainingScheduling::Auto),
                expected_guided
            );
        }
    }
}
