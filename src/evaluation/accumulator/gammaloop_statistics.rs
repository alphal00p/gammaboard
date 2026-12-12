use super::{GammaLoopAccumulatorState, ScalarAccumulatorState};
use crate::evaluation::evaluator::gammaloop::TrainingProjection;

impl GammaLoopAccumulatorState {
    /// Statistics use one independent queued draw, including misses,
    /// as the unit of every estimate and histogram.
    pub(crate) fn validate_stratified_samples(
        &self,
        expected: i64,
    ) -> Result<(), crate::core::EngineError> {
        use super::Accumulator;
        if self.sample_count() != expected {
            return Err(crate::core::EngineError::eval(
                "GammaLoop estimate must count every stratified attempt",
            ));
        }
        // Live receivers advance with the checked estimate in one transaction.
        // The upstream public sample_count excludes pending additions; obtaining
        // a snapshot here would undo the benefit of retaining the receiver.
        #[cfg(feature = "symbolica")]
        if self
            .observable_batch
            .as_ref()
            .is_some_and(|batch| batch.delta.sample_count() as i64 != expected)
        {
            return Err(crate::EngineError::eval(
                "observable delta must count every attempt",
            ));
        }
        #[cfg(feature = "symbolica")]
        if self
            .bundle
            .histograms
            .values()
            .any(|h| h.sample_count as i64 != expected)
        {
            return Err(crate::core::EngineError::eval(
                "GammaLoop histograms must count every stratified attempt, including misses",
            ));
        }
        Ok(())
    }
    pub fn real_mean(&self) -> f64 {
        self.estimate
            .component("real")
            .map(|component| component.state.mean())
            .unwrap_or_default()
    }

    pub fn imag_mean(&self) -> f64 {
        self.estimate
            .component("imag")
            .map(|component| component.state.mean())
            .unwrap_or_default()
    }

    pub fn abs_mean(&self) -> f64 {
        self.estimate.projection().state.mean()
    }

    pub fn real_stderr(&self) -> Option<f64> {
        self.estimate
            .component("real")
            .and_then(|component| component.state.stderr())
    }

    pub fn imag_stderr(&self) -> Option<f64> {
        self.estimate
            .component("imag")
            .and_then(|component| component.state.stderr())
    }

    pub fn abs_stderr(&self) -> Option<f64> {
        self.estimate.projection().state.stderr()
    }

    pub fn signal_to_noise(&self) -> f64 {
        self.estimate.signal_to_noise()
    }

    pub(crate) fn validate_values(&self) -> Result<(), crate::core::EngineError> {
        #[cfg(feature = "symbolica")]
        {
            if self.observable_accumulator.is_some()
                && (self.observable_batch.is_some() || !self.bundle.histograms.is_empty())
                || self.observable_batch.is_some() && !self.bundle.histograms.is_empty()
            {
                return Err(crate::EngineError::eval(
                    "mixed observable receiver representations",
                ));
            }
            super::gammaloop::validate_histogram_bundle(&self.bundle)?;
            // Every representation must count the same draws as the estimate, so
            // a corrupt payload fails its own batch rather than a later merge.
            if self
                .bundle
                .histograms
                .values()
                .any(|h| h.sample_count as i64 != self.estimate.projection().state.count)
            {
                return Err(crate::EngineError::eval(
                    "observable snapshot and estimate sample counts differ",
                ));
            }
            if let Some(receiver) = &self.observable_accumulator
                && receiver.histograms.values().any(|h| {
                    h.total_sample_count() as i64 != self.estimate.projection().state.count
                })
            {
                return Err(crate::EngineError::eval(
                    "observable receiver and estimate sample counts differ",
                ));
            }
            if let Some(batch) = &self.observable_batch {
                batch.validate()?;
                if batch.delta.sample_count() as i64 != self.estimate.projection().state.count {
                    return Err(crate::EngineError::eval(
                        "observable delta and estimate sample counts differ",
                    ));
                }
            }
        }
        self.estimate.validate()?;
        if let Some(state) = &self.training_auxiliary {
            state.validate()?;
            if state.count != self.estimate.projection().state.count {
                return Err(crate::core::EngineError::eval(
                    "inconsistent GammaLoop training sample count",
                ));
            }
        }
        Ok(())
    }

    /// The estimate's projection remains the complex norm, independently of
    /// which phase the evaluator returns for training.
    pub fn norm_statistics(&self) -> &ScalarAccumulatorState {
        &self.estimate.projection().state
    }

    pub fn training_statistics(&self) -> Option<&ScalarAccumulatorState> {
        match &self.training_projection {
            TrainingProjection::Real => self.estimate.component("real").map(|c| &c.state),
            TrainingProjection::Imag => self.estimate.component("imag").map(|c| &c.state),
            TrainingProjection::AbsSq | TrainingProjection::Component(_) => {
                self.training_auxiliary.as_deref().filter(|state| {
                    // A partial moment set cannot describe the complete accumulator.
                    state.count == self.norm_statistics().count
                })
            }
            TrainingProjection::Abs => Some(self.norm_statistics()),
        }
    }

    pub fn rsd(&self) -> Option<f64> {
        self.training_statistics()
            .filter(|state| state.count >= 2)
            .map(ScalarAccumulatorState::rsd)
    }

    pub fn ess(&self) -> Option<f64> {
        self.training_statistics().map(ScalarAccumulatorState::ess)
    }

    pub(super) fn validate_training_statistics(
        &self,
        other: &Self,
    ) -> Result<(), crate::core::EngineError> {
        if self.training_projection != other.training_projection
            || self.training_auxiliary.is_some() != other.training_auxiliary.is_some()
        {
            return Err(crate::core::EngineError::engine(
                "incompatible GammaLoop training statistics",
            ));
        }
        if let (Some(left), Some(right)) = (&self.training_auxiliary, &other.training_auxiliary) {
            left.validate_merge(right)?;
        }
        Ok(())
    }

    pub(super) fn merge_training_statistics(&mut self, other: &Self) {
        if let Some(incoming) = &other.training_auxiliary {
            if let Some(current) = &mut self.training_auxiliary {
                current.merge_plain(incoming.as_ref().clone());
            } else {
                self.training_auxiliary = Some(incoming.clone());
            }
        }
    }
}
