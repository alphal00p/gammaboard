//! The observable identity an evaluator declares before any batch completes.

use super::{AccumulatorState, GammaLoopAccumulatorState};
use crate::core::EngineError;
use crate::evaluation::{EvaluatorDescriptor, ObservableTrainingProjection};

/// The training projection and sparse observable definition every GammaLoop
/// contribution must carry. Checking each batch against them keeps a stale or
/// misconfigured worker from deciding the run's definition by finishing first.
#[derive(Debug, Clone)]
pub struct DeclaredObservables {
    training_projection: ObservableTrainingProjection,
    #[cfg(feature = "symbolica")]
    definition: Option<crate::evaluation::observables::ObservableBundleDefinition>,
}

impl DeclaredObservables {
    pub fn from_descriptor(descriptor: &EvaluatorDescriptor) -> Result<Self, EngineError> {
        Ok(Self {
            // Reduction trains with the same fallback; see `Evaluator::training_projection`.
            training_projection: descriptor
                .scalar_projection
                .clone()
                .unwrap_or(ObservableTrainingProjection::Abs),
            #[cfg(feature = "symbolica")]
            definition: descriptor
                .observable_schema
                .clone()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| {
                    EngineError::build(format!("invalid descriptor observable schema: {e}"))
                })?,
        })
    }

    /// Unbound dense snapshots carry no definition; their grid is checked on merge.
    pub fn check(&self, state: &AccumulatorState) -> Result<(), EngineError> {
        match state {
            AccumulatorState::Gammaloop(state) => self.check_gammaloop(state),
            AccumulatorState::Stratified(state) => {
                if let Some(pooled) = &state.pooled {
                    self.check_gammaloop(pooled)?;
                }
                #[cfg(feature = "symbolica")]
                {
                    let batches = state.histogram_batches.iter().map(|b| Some(&b.definition));
                    let receivers = state
                        .histogram_accumulators
                        .iter()
                        .map(|a| a.definition.as_ref());
                    let snapshots = state.histograms.iter().map(|s| s.definition.as_ref());
                    for definition in batches.chain(receivers).chain(snapshots).flatten() {
                        self.check_definition(definition)?;
                    }
                }
                Ok(())
            }
            AccumulatorState::Empty(_)
            | AccumulatorState::Vector(_)
            | AccumulatorState::FullVector(_) => Ok(()),
        }
    }

    fn check_gammaloop(&self, state: &GammaLoopAccumulatorState) -> Result<(), EngineError> {
        if state.training_projection != self.training_projection {
            return Err(EngineError::engine(format!(
                "training projection {:?} differs from the evaluator's {:?}",
                state.training_projection, self.training_projection
            )));
        }
        #[cfg(feature = "symbolica")]
        {
            let batch = state.observable_batch.as_ref().map(|b| &b.definition);
            let receiver = state
                .observable_accumulator
                .as_ref()
                .and_then(|a| a.definition.as_ref());
            for definition in [batch, receiver, state.bundle.definition.as_ref()]
                .into_iter()
                .flatten()
            {
                self.check_definition(definition)?;
            }
        }
        Ok(())
    }

    #[cfg(feature = "symbolica")]
    fn check_definition(
        &self,
        definition: &crate::evaluation::observables::ObservableBundleDefinition,
    ) -> Result<(), EngineError> {
        match &self.definition {
            Some(declared) if declared != definition => Err(EngineError::engine(
                "observable definition differs from the evaluator's declared schema",
            )),
            _ => Ok(()),
        }
    }
}

#[cfg(all(test, feature = "symbolica"))]
mod tests {
    use super::*;
    use crate::evaluation::observables::{BatchContribution, ObservableBundleDefinition};

    fn definition(x_max: f64) -> ObservableBundleDefinition {
        ObservableBundleDefinition::new(&serde_json::from_value(serde_json::json!({"quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"}},"observables":{"h":{"quantity":"x","x_min":0.,"x_max":x_max,"n_bins":1}}})).unwrap()).unwrap()
    }

    fn batch(definition: &ObservableBundleDefinition) -> AccumulatorState {
        let mut worker = definition.worker();
        let state = GammaLoopAccumulatorState {
            observable_batch: Some(BatchContribution {
                definition: definition.clone(),
                delta: worker.take_delta(),
            }),
            ..GammaLoopAccumulatorState::default()
        };
        AccumulatorState::Gammaloop(Box::new(state))
    }

    #[test]
    fn batches_must_carry_the_declared_definition_and_projection() {
        let declared = definition(1.);
        let mut descriptor = EvaluatorDescriptor::complex(
            crate::Domain::continuous(1),
            ObservableTrainingProjection::Abs,
        );
        descriptor.observable_schema = Some(serde_json::to_value(&declared).unwrap());
        let check = DeclaredObservables::from_descriptor(&descriptor).unwrap();
        check.check(&batch(&declared)).unwrap();
        let error = check
            .check(&batch(&definition(2.)))
            .unwrap_err()
            .to_string();
        assert!(error.contains("declared schema"), "{error}");

        let AccumulatorState::Gammaloop(mut state) = batch(&declared) else {
            unreachable!()
        };
        state.training_projection = ObservableTrainingProjection::Real;
        let error = check
            .check(&AccumulatorState::Gammaloop(state))
            .unwrap_err()
            .to_string();
        assert!(error.contains("training projection"), "{error}");

        // Without a declared schema only the projection is pinned.
        descriptor.observable_schema = None;
        let check = DeclaredObservables::from_descriptor(&descriptor).unwrap();
        check.check(&batch(&definition(2.))).unwrap();
    }

    /// A particle quantity over every outgoing particle has `pdgs = []`, a
    /// default FeynKit omits but cannot read back as absent. Declared schemas
    /// spell it out whatever policy other threads hold meanwhile.
    #[cfg(feature = "gammaloop")]
    #[test]
    fn schemas_of_quantities_over_all_particles_roundtrip_under_any_default_policy() {
        use feynkit_observables::{
            EventProcessingSettings, ParticleQuantitySettings, QuantitySettings,
        };
        use gammaboard_gammaloop::metadata::{to_value_with_defaults, to_value_without_defaults};
        use gammalooprs::utils::serde_utils::ShowDefaultsGuard;
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut settings: EventProcessingSettings = serde_json::from_value(
            serde_json::json!({"quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"}},
                "observables":{"h":{"quantity":"x","x_min":0.,"x_max":1.,"n_bins":2}}}),
        )
        .unwrap();
        let Some(QuantitySettings::Particle(particle)) = settings.quantities.get_mut("x") else {
            unreachable!()
        };
        *particle = ParticleQuantitySettings {
            pdgs: vec![],
            ..particle.clone()
        };
        let all = ObservableBundleDefinition::new(&settings).unwrap();
        let compact = to_value_without_defaults(&all).unwrap();
        assert!(
            serde_json::from_value::<ObservableBundleDefinition>(compact).is_err(),
            "the compact schema must fail to load, or this test checks nothing"
        );
        let expected = {
            let _defaults = ShowDefaultsGuard::new(true);
            serde_json::to_value(&all).unwrap()
        };
        let mut descriptor = EvaluatorDescriptor::complex(
            crate::Domain::continuous(1),
            ObservableTrainingProjection::Abs,
        );
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut show_defaults = false;
                while !stop.load(Ordering::Relaxed) {
                    let _defaults = ShowDefaultsGuard::new(show_defaults);
                    show_defaults = !show_defaults;
                    std::thread::yield_now();
                }
            });
            let declare = scope.spawn(|| {
                // Briefly: the policy changes for every test running meanwhile.
                for _ in 0..20 {
                    let schema = to_value_with_defaults(&all).unwrap();
                    assert_eq!(schema, expected);
                    let read: ObservableBundleDefinition =
                        serde_json::from_value(schema.clone()).unwrap();
                    assert_eq!(read, all);
                    descriptor.observable_schema = Some(schema);
                    DeclaredObservables::from_descriptor(&descriptor)
                        .unwrap()
                        .check(&batch(&all))
                        .unwrap();
                }
            });
            let result = declare.join();
            stop.store(true, Ordering::Relaxed);
            result.unwrap();
        });
    }
}
