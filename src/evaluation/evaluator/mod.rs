#[cfg(feature = "gammaloop")]
pub(crate) mod gammaloop;
#[cfg(not(feature = "gammaloop"))]
#[path = "gammaloop_disabled.rs"]
pub(crate) mod gammaloop;
#[cfg(feature = "gammaloop")]
mod gammaloop_metadata;
mod group_mean;
pub(crate) mod process;
#[cfg(feature = "symbolica")]
mod symbolica;
mod symbolica_config;
pub(crate) mod unit;
pub(crate) mod validation_cache;

use crate::Domain;
use crate::core::{AccumulatorConfig, EngineError, EvaluatorConfig};
use crate::evaluation::Evaluator;

use self::gammaloop::GammaLoopEvaluator;
use self::group_mean::GroupMeanEvaluator;
use self::process::ProcessEvaluator;
#[cfg(feature = "symbolica")]
use self::symbolica::SymbolicaEngine;
use self::unit::UnitEvaluator;
pub use gammaloop::GammaLoopParams;
pub use group_mean::GroupMeanParams;
pub use process::ProcessEvaluatorParams;
pub use symbolica_config::SymbolicaParams;
pub use unit::{UnitEvaluatorParams, UnitObservablesParams};

/// Side effects of building an evaluator; see [`EvaluatorConfig::build_with_report`].
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct BuildReport {
    /// What native code did to the building thread's floating-point control
    /// state. It has already been restored.
    pub float_environment_change: Option<crate::utils::float_env::FpControlChange>,
    /// Compiler-provenance warnings for the evaluator's physics state.
    pub warnings: Vec<String>,
}

fn log_state_warnings_once(warnings: &[String]) {
    use std::collections::BTreeSet;
    use std::sync::{LazyLock, Mutex};
    static LOGGED: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Default::default);
    if warnings.is_empty() {
        return;
    }
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    for warning in warnings {
        if logged.insert(warning.clone()) {
            tracing::warn!("{warning}");
        }
    }
}

impl EvaluatorConfig {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Gammaloop { .. } => "gammaloop",
            Self::Unit { .. } => "unit",
            Self::Symbolica { .. } => "symbolica",
            Self::ProcessEvaluator { .. } => "process_evaluator",
            Self::GroupMean { .. } => "group_mean",
        }
    }

    /// Whether [`Self::discover`] caches a process probe within this configuration.
    pub fn needs_discovery(&self) -> bool {
        match self {
            Self::ProcessEvaluator { .. } => true,
            Self::GroupMean { params } => params.child().needs_discovery(),
            Self::Gammaloop { .. } | Self::Unit { .. } | Self::Symbolica { .. } => false,
        }
    }

    /// Loading compiled integrands must not switch this thread to flush-to-zero;
    /// see [`crate::utils::float_env`].
    pub fn build(&self) -> Result<Box<dyn Evaluator>, EngineError> {
        self.build_with_report().0
    }

    /// Build, restoring the thread's floating-point environment, and report what
    /// native code changed together with warnings about the physics state's
    /// compiler provenance. Each distinct warning is also logged once per process.
    pub fn build_with_report(&self) -> (Result<Box<dyn Evaluator>, EngineError>, BuildReport) {
        use crate::utils::float_env;
        let (built, change) =
            float_env::observe(&float_env::EVALUATOR_BUILD, || self.build_native());
        let warnings = self.state_warnings(change.as_ref());
        log_state_warnings_once(&warnings);
        (
            built,
            BuildReport {
                float_environment_change: change,
                warnings,
            },
        )
    }

    /// Warnings about a GammaLoop state whose libraries change, or may change, the
    /// floating-point environment. `build_change` is what building this
    /// configuration did; without it only recorded provenance is assessed.
    /// Reads metadata only; no library is loaded.
    pub fn state_warnings(
        &self,
        build_change: Option<&crate::utils::float_env::FpControlChange>,
    ) -> Vec<String> {
        #[cfg(feature = "gammaloop")]
        if let Self::Gammaloop { params } = self {
            use crate::evaluation::gammaloop_provenance as provenance;
            // Failures to describe the state are reported by the build or validation itself.
            let Ok(description) = gammaloop_metadata::inspect(params) else {
                return Vec::new();
            };
            let status =
                provenance::read(&description.path, &description.reader.metadata().revision);
            return provenance::assess(&description.path, &status, build_change)
                .into_iter()
                .collect();
        }
        let _ = build_change;
        Vec::new()
    }

    fn build_native(&self) -> Result<Box<dyn Evaluator>, EngineError> {
        // `FpControlGuard` restores only x86-64's MXCSR. Elsewhere a loaded library
        // could leave flush-to-zero set (FPCR.FZ on aarch64) and break histogram
        // moments, so the untested platforms are refused.
        #[cfg(not(target_arch = "x86_64"))]
        if matches!(self, Self::Gammaloop { .. } | Self::Symbolica { .. }) {
            return Err(EngineError::build(format!(
                "native GammaLoop and Symbolica evaluators require x86-64, not {}: \
                 the floating-point environment guard covers only MXCSR",
                std::env::consts::ARCH
            )));
        }
        match self {
            Self::Gammaloop { params } => {
                Ok(Box::new(GammaLoopEvaluator::from_params(params.clone())?))
            }
            Self::Unit { params } => Ok(Box::new(UnitEvaluator::from_params(params.clone())?)),
            #[cfg(feature = "symbolica")]
            Self::Symbolica { params } => {
                Ok(Box::new(SymbolicaEngine::from_params(params.clone())?))
            }
            #[cfg(not(feature = "symbolica"))]
            Self::Symbolica { .. } => Err(EngineError::build(
                "evaluator.kind = \"symbolica\" requires the \"symbolica\" build feature",
            )),
            Self::ProcessEvaluator { params } => {
                Ok(Box::new(ProcessEvaluator::from_params(params.clone())?))
            }
            Self::GroupMean { params } => Ok(Box::new(GroupMeanEvaluator::new(params)?)),
        }
    }

    pub fn resolve_domain(&self) -> Result<Domain, EngineError> {
        match self {
            Self::Gammaloop { params } => {
                #[cfg(feature = "gammaloop")]
                {
                    validation_cache::resolve_domain(params.clone())
                }
                #[cfg(not(feature = "gammaloop"))]
                {
                    GammaLoopEvaluator::resolve_domain_from_params(params.clone())
                }
            }
            Self::Unit { params } => Ok(Domain::rectangular(
                params.continuous_dims,
                params.discrete_dims,
            )),
            Self::Symbolica { params } => Ok(Domain::continuous(params.args.len())),
            Self::ProcessEvaluator { params } => params
                .domain
                .clone()
                .map(Ok)
                .unwrap_or_else(|| params.resolve_descriptor().map(|d| d.domain)),
            Self::GroupMean { params } => params.domain(&params.child().resolve_domain()?),
        }
    }

    /// Why building this configuration needs a fresh process, if it does: a
    /// GammaLoop state cannot share a process with another one, whose symbols
    /// may collide with its own. Reads metadata only.
    pub fn process_restart_reason(&self) -> Result<Option<String>, EngineError> {
        #[cfg(feature = "gammaloop")]
        if let Self::Gammaloop { params } = self {
            return GammaLoopEvaluator::process_restart_reason(params);
        }
        Ok(None)
    }

    pub fn resolve_metadata(&self) -> Result<serde_json::Value, EngineError> {
        #[cfg(feature = "gammaloop")]
        if let Self::Gammaloop { params } = self {
            return Ok(gammaloop_metadata::inspect(params)?.metadata(params));
        }
        // A GammaLoop child is inspected, not loaded and warmed up.
        if let Self::GroupMean { params } = self {
            return Ok(params.metadata(params.child().resolve_metadata()?));
        }
        Ok(self.build()?.metadata())
    }

    pub fn resolve_descriptor(&self) -> Result<crate::EvaluatorDescriptor, EngineError> {
        #[cfg(feature = "gammaloop")]
        if let Self::Gammaloop { params } = self {
            return gammaloop_metadata::descriptor(&*gammaloop_metadata::inspect(params)?, params);
        }
        match self {
            Self::ProcessEvaluator { params } => params.resolve_descriptor(),
            Self::GroupMean { params } => params.descriptor(params.child().resolve_descriptor()?),
            _ => self.descriptor_for_domain(self.resolve_domain()?),
        }
    }

    /// The descriptor known without spawning a process: GammaLoop reads its
    /// saved metadata, and a process evaluator needs a discovered descriptor.
    pub fn declared_descriptor(
        &self,
        domain: &Domain,
    ) -> Result<Option<crate::EvaluatorDescriptor>, EngineError> {
        match self {
            Self::ProcessEvaluator { params } if params.descriptor.is_none() => Ok(None),
            Self::ProcessEvaluator { params } => params.resolve_descriptor().map(Some),
            #[cfg(feature = "gammaloop")]
            Self::Gammaloop { .. } => self.resolve_descriptor().map(Some),
            _ => self.descriptor_for_domain(domain.clone()).map(Some),
        }
    }

    /// Reuse an already validated run domain when checking output capabilities.
    /// This must not reload a native physics state for every task preflight, so
    /// GammaLoop observable components are only checked against the state's
    /// observable definition by [`Self::resolve_descriptor`] and by workers.
    pub fn descriptor_for_domain(
        &self,
        domain: Domain,
    ) -> Result<crate::EvaluatorDescriptor, EngineError> {
        let d = match self {
            Self::Gammaloop { params } => {
                params
                    .validate_outputs()
                    .map_err(EngineError::invalid_input)?;
                let mut d =
                    crate::EvaluatorDescriptor::complex(domain, params.training_projection.clone());
                d.components
                    .extend(params.observable_components.keys().cloned());
                d.observables = true;
                d.details = true;
                d.diagnostics = true;
                d
            }
            Self::Unit { params } => {
                params.validate()?;
                params.descriptor(domain)
            }
            Self::Symbolica { params } => crate::EvaluatorDescriptor::values(
                domain,
                match &params.source {
                    symbolica_config::SymbolicaSource::Expressions { components, .. } => {
                        components.clone()
                    }
                    _ => vec!["value".into(), "real".into(), "imag".into()],
                },
            ),
            Self::ProcessEvaluator { params } => return params.resolve_descriptor(),
            Self::GroupMean { params } => {
                let child = params
                    .child()
                    .descriptor_for_domain(params.view_domain(&domain)?)?;
                return params.descriptor(child);
            }
        };
        d.validate().map_err(EngineError::build)?;
        Ok(d)
    }
    pub fn discover(&mut self) -> Result<crate::EvaluatorDescriptor, EngineError> {
        if let Self::GroupMean { params } = self {
            return params.discover();
        }
        let descriptor = self.resolve_descriptor()?;
        if let Self::ProcessEvaluator { params } = self {
            // Cache discovery so tasks do not spawn repeated metadata probes.
            params.domain = Some(descriptor.domain.clone());
            params.descriptor = Some(descriptor.clone());
        }
        Ok(descriptor)
    }
    pub fn validate_accumulator_config(
        &self,
        config: &AccumulatorConfig,
        domain: &Domain,
    ) -> Result<(), EngineError> {
        crate::evaluation::contract::plan(&self.descriptor_for_domain(domain.clone())?, config)?;
        #[cfg(not(feature = "symbolica"))]
        if matches!(config, AccumulatorConfig::Gammaloop) {
            return Err(EngineError::build(
                "observable accumulation requires symbolica feature",
            ));
        }
        Ok(())
    }
}

#[cfg(all(test, not(feature = "gammaloop")))]
mod no_gammaloop_tests {
    use super::{GammaLoopEvaluator, GammaLoopParams};

    #[test]
    fn gammaloop_build_reports_disabled_feature() {
        let err = match GammaLoopEvaluator::from_params(GammaLoopParams::default()) {
            Ok(_) => panic!("gammaloop should not build without the feature"),
            Err(err) => err,
        };

        assert!(
            err.to_string()
                .contains("requires a gammaboard build with `--features gammaloop`")
        );
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[test]
    fn gammaloop_output_validation_reuses_the_resolved_domain() {
        let evaluator = EvaluatorConfig::Gammaloop {
            params: GammaLoopParams {
                state_folder: "/missing-state-output-validation-must-not-load".into(),
                ..Default::default()
            },
        };
        evaluator
            .validate_accumulator_config(
                &AccumulatorConfig::FullVector {
                    components: vec!["real".into()],
                },
                &Domain::continuous(3),
            )
            .unwrap();
    }

    #[test]
    fn process_output_contract_accepts_both_storage_modes_and_rejects_mismatches() {
        let evaluator: EvaluatorConfig = serde_json::from_value(serde_json::json!({
            "kind": "process_evaluator", "command": ["worker"],
            "domain": Domain::continuous(1),
            "descriptor": {"domain": Domain::continuous(1), "components": ["value"]}
        }))
        .unwrap();
        for config in [
            AccumulatorConfig::scalar(),
            AccumulatorConfig::FullVector {
                components: vec!["value".into()],
            },
        ] {
            evaluator
                .validate_accumulator_config(&config, &Domain::continuous(1))
                .unwrap();
        }
        for config in [
            AccumulatorConfig::Gammaloop,
            AccumulatorConfig::FullVector {
                components: vec!["other".into()],
            },
        ] {
            assert!(
                evaluator
                    .validate_accumulator_config(&config, &Domain::continuous(1))
                    .is_err()
            );
        }
    }

    #[test]
    fn flagged_row_rejection_is_opt_in_and_absent_from_default_configurations() {
        let card = r#"
            kind = "gammaloop"
            state_folder = "/state"
            training_projection = "abs"
        "#;
        let config: crate::EvaluatorConfig = toml::from_str(card).unwrap();
        let crate::EvaluatorConfig::Gammaloop { params: legacy } = config else {
            panic!("expected a GammaLoop evaluator")
        };
        assert!(!legacy.reject_flagged_rows);
        assert!(!GammaLoopParams::default().reject_flagged_rows);
        // Stored default configurations keep exactly their previous fields.
        let stored = serde_json::to_value(crate::EvaluatorConfig::Gammaloop {
            params: legacy.clone(),
        })
        .unwrap();
        assert_eq!(
            stored,
            serde_json::json!({
                "kind": "gammaloop",
                "state_folder": "/state",
                "process_id": null,
                "integrand_name": null,
                "momentum_space": false,
                "use_f128": false,
                "training_projection": "abs",
                "preprocessing": {"read_only": true},
            })
        );

        let strict = GammaLoopParams {
            reject_flagged_rows: true,
            ..legacy.clone()
        };
        let parsed: crate::EvaluatorConfig =
            toml::from_str(&format!("{card}reject_flagged_rows = true\n")).unwrap();
        assert_eq!(
            parsed,
            crate::EvaluatorConfig::Gammaloop {
                params: strict.clone()
            }
        );
        let stored = serde_json::to_value(&parsed).unwrap();
        assert_eq!(stored["reject_flagged_rows"], serde_json::json!(true));
        assert_eq!(
            serde_json::from_value::<crate::EvaluatorConfig>(stored).unwrap(),
            parsed
        );
        let written = toml::to_string(&strict).unwrap();
        assert_eq!(toml::from_str::<GammaLoopParams>(&written).unwrap(), strict);
        // The setting changes no output contract.
        let domain = crate::Domain::continuous(3);
        assert_eq!(
            parsed.descriptor_for_domain(domain.clone()).unwrap(),
            crate::EvaluatorConfig::Gammaloop { params: legacy }
                .descriptor_for_domain(domain)
                .unwrap()
        );
        for card in ["reject_flagged_rows = 1", "reject_flagged_row = true"] {
            assert!(toml::from_str::<GammaLoopParams>(card).is_err(), "{card}");
        }
    }

    #[test]
    fn flagged_row_zeroing_is_opt_in_absent_by_default_and_excludes_rejection() {
        let card = r#"
            kind = "gammaloop"
            state_folder = "/state"
            training_projection = "abs"
        "#;
        let config: crate::EvaluatorConfig = toml::from_str(card).unwrap();
        let crate::EvaluatorConfig::Gammaloop { params: legacy } = config else {
            panic!("expected a GammaLoop evaluator")
        };
        assert!(!legacy.zero_flagged_rows);
        assert!(!GammaLoopParams::default().zero_flagged_rows);
        let stored = serde_json::to_value(&legacy).unwrap();
        assert!(stored.get("zero_flagged_rows").is_none(), "{stored}");
        assert!(
            !toml::to_string(&legacy)
                .unwrap()
                .contains("zero_flagged_rows")
        );

        let zeroing = GammaLoopParams {
            zero_flagged_rows: true,
            ..legacy.clone()
        };
        let parsed: crate::EvaluatorConfig =
            toml::from_str(&format!("{card}zero_flagged_rows = true\n")).unwrap();
        assert_eq!(
            parsed,
            crate::EvaluatorConfig::Gammaloop {
                params: zeroing.clone()
            }
        );
        let stored = serde_json::to_value(&parsed).unwrap();
        assert_eq!(stored["zero_flagged_rows"], serde_json::json!(true));
        assert!(stored.get("reject_flagged_rows").is_none());
        assert_eq!(
            serde_json::from_value::<crate::EvaluatorConfig>(stored).unwrap(),
            parsed
        );
        let written = toml::to_string(&zeroing).unwrap();
        assert_eq!(
            toml::from_str::<GammaLoopParams>(&written).unwrap(),
            zeroing
        );
        // The setting changes no output contract, also with named components.
        let domain = crate::Domain::continuous(3);
        assert_eq!(
            parsed.descriptor_for_domain(domain.clone()).unwrap(),
            crate::EvaluatorConfig::Gammaloop {
                params: legacy.clone()
            }
            .descriptor_for_domain(domain.clone())
            .unwrap()
        );
        let mut named = zeroing.clone();
        named.observable_components.insert(
            "M0".into(),
            gammaboard_gammaloop::config::ObservableComponent {
                observable: "b".into(),
                bins: vec![(0.into(), 1.0)],
                projection: gammaboard_gammaloop::config::CombinationProjection::Real,
            },
        );
        assert!(named.validate_outputs().is_ok());

        // Rejecting and zeroing the same rows are mutually exclusive.
        let both = GammaLoopParams {
            reject_flagged_rows: true,
            ..zeroing
        };
        let error = both.validate_outputs().unwrap_err();
        assert!(
            error.contains("reject_flagged_rows and zero_flagged_rows are mutually exclusive"),
            "{error}"
        );
        let both = crate::EvaluatorConfig::Gammaloop { params: both };
        assert!(both.descriptor_for_domain(domain).is_err());
        let parsed: crate::EvaluatorConfig = toml::from_str(&format!(
            "{card}reject_flagged_rows = true\nzero_flagged_rows = true\n"
        ))
        .unwrap();
        assert_eq!(parsed, both);
        for card in ["zero_flagged_rows = 1", "zero_flagged_row = true"] {
            assert!(toml::from_str::<GammaLoopParams>(card).is_err(), "{card}");
        }
    }
}
