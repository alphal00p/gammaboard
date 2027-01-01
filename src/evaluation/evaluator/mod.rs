#[cfg(feature = "gammaloop")]
pub(crate) mod gammaloop;
#[cfg(not(feature = "gammaloop"))]
#[path = "gammaloop_disabled.rs"]
pub(crate) mod gammaloop;
#[cfg(feature = "gammaloop")]
mod gammaloop_metadata;
pub(crate) mod process;
#[cfg(feature = "symbolica")]
mod symbolica;
mod symbolica_config;
mod symmetry_quotient;
pub(crate) mod unit;
pub(crate) mod validation_cache;

use crate::Domain;
use crate::core::{AccumulatorConfig, EngineError, EvaluatorConfig};
use crate::evaluation::Evaluator;

use self::gammaloop::GammaLoopEvaluator;
use self::process::ProcessEvaluator;
#[cfg(feature = "symbolica")]
use self::symbolica::SymbolicaEngine;
use self::symmetry_quotient::SymmetryQuotientEvaluator;
use self::unit::UnitEvaluator;
pub use gammaloop::GammaLoopParams;
pub use process::ProcessEvaluatorParams;
pub use symbolica_config::SymbolicaParams;
pub use symmetry_quotient::{
    NamedAxis, SymmetryAxis, SymmetryMode, SymmetryQuotientParams, SymmetrySphereMap,
    SymmetryVerificationConfig,
};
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

/// Runs `build` under one observation of the floating-point environment and, after it has
/// been restored, the startup checks. `assess` turns what the build changed into warnings.
fn build_and_verify(
    build: impl FnOnce() -> Result<Box<dyn Evaluator>, EngineError>,
    assess: impl FnOnce(Option<&crate::utils::float_env::FpControlChange>) -> Vec<String>,
) -> (Result<Box<dyn Evaluator>, EngineError>, BuildReport) {
    use crate::utils::float_env;
    let (built, build_change) = float_env::observe(&float_env::EVALUATOR_BUILD, build);
    let warnings = assess(build_change.as_ref());
    log_state_warnings_once(&warnings);
    let (verified, check_change) = float_env::observe(&float_env::EVALUATOR_STARTUP_CHECK, || {
        built.and_then(|mut evaluator| {
            evaluator.verify_startup()?;
            Ok(evaluator)
        })
    });
    (
        verified,
        BuildReport {
            float_environment_change: build_change.or(check_change),
            warnings,
        },
    )
}

impl EvaluatorConfig {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Gammaloop { .. } => "gammaloop",
            Self::Unit { .. } => "unit",
            Self::Symbolica { .. } => "symbolica",
            Self::ProcessEvaluator { .. } => "process_evaluator",
            Self::SymmetryQuotient { .. } => "symmetry_quotient",
        }
    }

    /// Whether [`Self::discover`] caches a process probe within this configuration.
    pub fn needs_discovery(&self) -> bool {
        match self {
            Self::ProcessEvaluator { .. } => true,
            Self::SymmetryQuotient { params } => params.child().needs_discovery(),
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
    /// The evaluator's own [startup checks](Evaluator::verify_startup) run in the
    /// restored environment, and fail the build.
    pub fn build_with_report(&self) -> (Result<Box<dyn Evaluator>, EngineError>, BuildReport) {
        build_and_verify(|| self.build_native(), |change| self.state_warnings(change))
    }

    /// Warnings about a GammaLoop state, also as the child of a wrapper, whose libraries
    /// change, or may change, the floating-point environment. `build_change` is what
    /// building this configuration did; without it only recorded provenance is assessed.
    /// Reads metadata only; no library is loaded.
    pub fn state_warnings(
        &self,
        build_change: Option<&crate::utils::float_env::FpControlChange>,
    ) -> Vec<String> {
        #[cfg(feature = "gammaloop")]
        if let Some(params) = self.gammaloop_params() {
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

    /// The native GammaLoop configuration this evaluates, directly or as the child of a
    /// wrapper.
    pub fn gammaloop_params(&self) -> Option<&GammaLoopParams> {
        match self {
            Self::Gammaloop { params } => Some(params),
            Self::SymmetryQuotient { params } => params.child().gammaloop_params(),
            Self::Unit { .. } | Self::Symbolica { .. } | Self::ProcessEvaluator { .. } => None,
        }
    }

    /// Points the native GammaLoop configuration, direct or the child of a wrapper, at
    /// `folder`. Returns whether there is one.
    pub fn set_gammaloop_state_folder(&mut self, folder: std::path::PathBuf) -> bool {
        match self {
            Self::Gammaloop { params } => {
                params.state_folder = folder;
                true
            }
            Self::SymmetryQuotient { params } => params.set_gammaloop_state_folder(folder),
            Self::Unit { .. } | Self::Symbolica { .. } | Self::ProcessEvaluator { .. } => false,
        }
    }

    /// Build without observing the floating-point environment. Only
    /// [`Self::build_with_report`] and a wrapper building its child call this, so one
    /// observation covers the whole tree and reports what its native code changed.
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
            Self::SymmetryQuotient { params } => {
                Ok(Box::new(SymmetryQuotientEvaluator::new(params)?))
            }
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
            Self::SymmetryQuotient { params } => params.domain(&params.child().resolve_domain()?),
        }
    }

    /// Why building this configuration needs a fresh process, if it does: a
    /// GammaLoop state, also as the child of a wrapper, cannot share a process with
    /// another one, whose symbols may collide with its own. Reads metadata only.
    pub fn process_restart_reason(&self) -> Result<Option<String>, EngineError> {
        #[cfg(feature = "gammaloop")]
        if let Some(params) = self.gammaloop_params() {
            return GammaLoopEvaluator::process_restart_reason(params);
        }
        Ok(None)
    }

    pub fn resolve_metadata(&self) -> Result<serde_json::Value, EngineError> {
        #[cfg(feature = "gammaloop")]
        if let Self::Gammaloop { params } = self {
            return Ok(gammaloop_metadata::inspect(params)?.metadata(params));
        }
        // A GammaLoop child is inspected, not loaded and evaluated.
        if let Self::SymmetryQuotient { params } = self {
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
            Self::SymmetryQuotient { params } => {
                params.descriptor(params.child().resolve_descriptor()?)
            }
            _ => self.descriptor_for_domain(self.resolve_domain()?),
        }
    }

    /// The descriptor known without spawning a process: GammaLoop reads its
    /// saved metadata, and a process evaluator needs a discovered descriptor. A
    /// wrapper adapts its child's descriptor, if that is known.
    pub fn declared_descriptor(
        &self,
        domain: &Domain,
    ) -> Result<Option<crate::EvaluatorDescriptor>, EngineError> {
        match self {
            Self::ProcessEvaluator { params } if params.descriptor.is_none() => Ok(None),
            Self::ProcessEvaluator { params } => params.resolve_descriptor().map(Some),
            #[cfg(feature = "gammaloop")]
            Self::Gammaloop { .. } => self.resolve_descriptor().map(Some),
            Self::SymmetryQuotient { params } => params
                .child()
                .declared_descriptor(&params.child_domain(domain)?)?
                .map(|child| params.descriptor(child))
                .transpose(),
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
            Self::SymmetryQuotient { params } => {
                let child = params
                    .child()
                    .descriptor_for_domain(params.child_domain(&domain)?)?;
                return params.descriptor(child);
            }
        };
        d.validate().map_err(EngineError::build)?;
        Ok(d)
    }
    pub fn discover(&mut self) -> Result<crate::EvaluatorDescriptor, EngineError> {
        if let Self::SymmetryQuotient { params } = self {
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
}
