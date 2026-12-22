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

#[cfg(test)]
thread_local! {
    /// Native code a test runs on this thread as if every leaf evaluator build
    /// loaded it first.
    static LEAF_BUILD_HOOK: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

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
    /// floating-point environment, also when a group's views evaluate it.
    /// `build_change` is what building this configuration did; without it only
    /// recorded provenance is assessed. Reads metadata only; no library is loaded.
    pub fn state_warnings(
        &self,
        build_change: Option<&crate::utils::float_env::FpControlChange>,
    ) -> Vec<String> {
        // Only native GammaLoop states have a recorded provenance.
        #[cfg(not(feature = "gammaloop"))]
        let _ = build_change;
        match self {
            #[cfg(feature = "gammaloop")]
            Self::Gammaloop { params } => {
                use crate::evaluation::gammaloop_provenance as provenance;
                // Failures to describe the state are reported by the build or validation itself.
                let Ok(description) = gammaloop_metadata::inspect(params) else {
                    return Vec::new();
                };
                let status =
                    provenance::read(&description.path, &description.reader.metadata().revision);
                provenance::assess(&description.path, &status, build_change)
                    .into_iter()
                    .collect()
            }
            // Building the group built its child, so the change is the child's.
            Self::GroupMean { params } => params.child().state_warnings(build_change),
            _ => Vec::new(),
        }
    }

    /// The native GammaLoop configuration this evaluates, directly or as a
    /// group's child.
    pub fn gammaloop_params(&self) -> Option<&GammaLoopParams> {
        match self {
            Self::Gammaloop { params } => Some(params),
            Self::GroupMean { params } => params.child().gammaloop_params(),
            Self::Unit { .. } | Self::Symbolica { .. } | Self::ProcessEvaluator { .. } => None,
        }
    }

    /// Points the native GammaLoop configuration, direct or a group's child, at
    /// `folder`. Returns whether there is one.
    pub fn set_gammaloop_state_folder(&mut self, folder: std::path::PathBuf) -> bool {
        match self {
            Self::Gammaloop { params } => {
                params.state_folder = folder;
                true
            }
            Self::GroupMean { params } => params.set_gammaloop_state_folder(folder),
            Self::Unit { .. } | Self::Symbolica { .. } | Self::ProcessEvaluator { .. } => false,
        }
    }

    /// Build without observing the floating-point environment. Only
    /// [`Self::build_with_report`] and a group building its child call this, so
    /// one observation covers the whole tree and reports what its native code changed.
    pub(crate) fn build_native(&self) -> Result<Box<dyn Evaluator>, EngineError> {
        #[cfg(test)]
        if !matches!(self, Self::GroupMean { .. }) {
            LEAF_BUILD_HOOK.with(|hook| hook.get().map(|hook| hook()));
        }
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
    /// GammaLoop state, also one a group's views evaluate, cannot share a process
    /// with another one, whose symbols may collide with its own. Reads metadata only.
    pub fn process_restart_reason(&self) -> Result<Option<String>, EngineError> {
        #[cfg(feature = "gammaloop")]
        {
            self.restart_reason_among(&gammaloop::loaded_states())
        }
        #[cfg(not(feature = "gammaloop"))]
        Ok(None)
    }

    /// [`Self::process_restart_reason`] for a process that has loaded `loaded`.
    /// A group's views load its child's state, so a group restarts as its child.
    #[cfg(feature = "gammaloop")]
    fn restart_reason_among(
        &self,
        loaded: &[gammaloop::StateIdentity],
    ) -> Result<Option<String>, EngineError> {
        match self {
            Self::Gammaloop { params } => GammaLoopEvaluator::restart_reason_among(loaded, params),
            Self::GroupMean { params } => params.child().restart_reason_among(loaded),
            Self::Unit { .. } | Self::Symbolica { .. } | Self::ProcessEvaluator { .. } => Ok(None),
        }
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
    /// saved metadata, and a process evaluator needs a discovered descriptor. A
    /// group declares its child's descriptor, repacked, or none when its child
    /// declares none.
    pub fn declared_descriptor(
        &self,
        domain: &Domain,
    ) -> Result<Option<crate::EvaluatorDescriptor>, EngineError> {
        match self {
            Self::ProcessEvaluator { params } if params.descriptor.is_none() => Ok(None),
            Self::ProcessEvaluator { params } => params.resolve_descriptor().map(Some),
            #[cfg(feature = "gammaloop")]
            Self::Gammaloop { .. } => self.resolve_descriptor().map(Some),
            Self::GroupMean { params } => params
                .child()
                .declared_descriptor(&params.view_domain(domain)?)?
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

/// Group means of native GammaLoop states, on metadata-only states.
#[cfg(all(test, feature = "gammaloop"))]
mod grouped_gammaloop_tests {
    use super::*;
    use crate::evaluation::accumulator::{
        AccumulatorState, DeclaredObservables, GammaLoopAccumulatorState,
    };
    use crate::evaluation::observables::{BatchContribution, ObservableBundleDefinition};
    use gammaloop_api::state_metadata::ObservableMetadata;
    use serde_json::json;
    use std::num::NonZeroUsize;
    use std::path::Path;

    /// Saves a metadata-only state with a continuous domain, so that it can be
    /// grouped, and a histogram of `bins` bins, if any.
    fn state(root: &Path, bins: Option<usize>) -> GammaLoopParams {
        let mut metadata = gammaloop_metadata::tests::fixture_metadata();
        let integrand = &mut metadata.processes[0].integrands[0];
        integrand.settings["sampling"] = json!({"graphs": "summed"});
        if let Some(bins) = bins {
            let settings = json!({
                "quantities": {"b_cos": {"type": "particle", "pdgs": [5],
                    "computation": "scalar", "quantity": "CosTheta", "beam_pdg": 11}},
                "observables": {"b_hemispheres": {"quantity": "b_cos", "phase": "real",
                    "x_min": -1.0, "x_max": 1.0, "n_bins": bins}}
            });
            let definition =
                ObservableBundleDefinition::new(&serde_json::from_value(settings.clone()).unwrap())
                    .unwrap();
            for key in ["quantities", "observables"] {
                integrand.settings[key] = settings[key].clone();
            }
            integrand.observables = Some(ObservableMetadata {
                definition_id: definition.id(),
                definition,
                histograms: Default::default(),
            });
        }
        gammaloop_metadata::tests::save(root, metadata);
        GammaLoopParams {
            state_folder: root.into(),
            ..Default::default()
        }
    }

    fn direct(params: &GammaLoopParams) -> EvaluatorConfig {
        EvaluatorConfig::Gammaloop {
            params: params.clone(),
        }
    }

    fn group(child: EvaluatorConfig) -> EvaluatorConfig {
        EvaluatorConfig::GroupMean {
            params: GroupMeanParams::new(NonZeroUsize::new(2).unwrap(), child).unwrap(),
        }
    }

    fn unit() -> EvaluatorConfig {
        toml::from_str("kind = 'unit'\ncontinuous_dims = 1").unwrap()
    }

    #[test]
    fn grouped_states_need_a_fresh_process_like_direct_ones() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (state(a.path(), None), state(b.path(), None));
        let identity = |params| GammaLoopEvaluator::state_identity(params).unwrap();
        let (loaded_a, loaded_b) = (identity(&a), identity(&b));
        assert_ne!(loaded_a, loaded_b);
        let configs = [direct(&a), group(direct(&a)), direct(&b), group(direct(&b))];
        let reasons = |loaded: &[gammaloop::StateIdentity]| {
            configs
                .iter()
                .map(|config| config.restart_reason_among(loaded).unwrap())
                .collect::<Vec<_>>()
        };
        // A fresh process loads either state, directly or grouped.
        assert_eq!(reasons(&[]), [None, None, None, None]);
        // A worker that loaded A, directly or as a group's child, records A: it
        // may switch between direct and grouped A, but neither form of B.
        let after_a = reasons(std::slice::from_ref(&loaded_a));
        assert_eq!(after_a[..2], [None, None]);
        let after_b = reasons(std::slice::from_ref(&loaded_b));
        assert_eq!(after_b[2..], [None, None]);
        for (reason, loaded, wanted) in [
            (&after_a[2], &loaded_a, &loaded_b),
            (&after_a[3], &loaded_a, &loaded_b),
            (&after_b[0], &loaded_b, &loaded_a),
            (&after_b[1], &loaded_b, &loaded_a),
        ] {
            let reason = reason
                .as_deref()
                .expect("another state needs a fresh process");
            for state in [loaded, wanted] {
                assert!(reason.contains(&*state.0.to_string_lossy()), "{reason}");
            }
        }
        // Evaluators without a GammaLoop state never restart.
        for config in [unit(), group(unit())] {
            assert_eq!(
                config
                    .restart_reason_among(std::slice::from_ref(&loaded_a))
                    .unwrap(),
                None
            );
            assert_eq!(config.process_restart_reason().unwrap(), None);
        }
        // A grouped state that cannot be described fails like a direct one.
        let missing = GammaLoopParams {
            state_folder: "/missing-grouped-gammaloop-state".into(),
            ..Default::default()
        };
        assert!(group(direct(&missing)).restart_reason_among(&[]).is_err());
    }

    #[test]
    fn grouped_states_declare_the_saved_observable_schema() {
        let (root, stale) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let params = state(root.path(), Some(2));
        // What a worker of this state, and a stale worker of another, would send.
        let definition = |params| {
            gammaloop_metadata::inspect(params)
                .unwrap()
                .integrand
                .observables
                .as_ref()
                .unwrap()
                .definition
                .clone()
        };
        let declared_definition = definition(&params);
        let stale_definition = definition(&state(stale.path(), Some(3)));
        assert_ne!(declared_definition, stale_definition);
        let child = direct(&params);
        let config = group(child.clone());
        let child_domain = child.resolve_domain().unwrap();
        let domain = config.resolve_domain().unwrap();
        let Domain::Rectangular {
            continuous_dims, ..
        } = child_domain
        else {
            panic!("a continuous child domain: {child_domain:?}")
        };
        assert_eq!(domain, Domain::continuous(2 * continuous_dims));

        let child_declared = child.declared_descriptor(&child_domain).unwrap().unwrap();
        let declared = config.declared_descriptor(&domain).unwrap().unwrap();
        assert!(declared.observable_schema.is_some());
        assert_eq!(declared, config.resolve_descriptor().unwrap());
        assert_eq!(
            declared,
            crate::EvaluatorDescriptor {
                domain: domain.clone(),
                ..child_declared
            }
        );
        // Without the saved schema a stale worker's batch would decide the definition.
        assert_eq!(
            config
                .descriptor_for_domain(domain.clone())
                .unwrap()
                .observable_schema,
            None
        );

        let batch = |definition: &ObservableBundleDefinition| {
            let mut worker = definition.worker();
            AccumulatorState::Gammaloop(Box::new(GammaLoopAccumulatorState {
                training_projection: declared.scalar_projection.clone().unwrap(),
                observable_batch: Some(BatchContribution {
                    definition: definition.clone(),
                    delta: worker.take_delta(),
                }),
                ..GammaLoopAccumulatorState::default()
            }))
        };
        let check = DeclaredObservables::from_descriptor(&declared).unwrap();
        check.check(&batch(&declared_definition)).unwrap();
        let error = check
            .check(&batch(&stale_definition))
            .unwrap_err()
            .to_string();
        assert!(error.contains("declared schema"), "{error}");

        // A group declares no descriptor when its child declares none.
        let process: EvaluatorConfig = serde_json::from_value(json!({
            "kind": "process_evaluator", "command": ["worker"],
            "domain": Domain::continuous(3)
        }))
        .unwrap();
        assert_eq!(
            group(process)
                .declared_descriptor(&Domain::continuous(6))
                .unwrap(),
            None
        );
        // A domain that does not split into the group's views is rejected.
        assert!(config.declared_descriptor(&Domain::continuous(3)).is_err());
    }

    #[test]
    fn grouped_states_report_compiler_provenance_warnings() {
        use crate::evaluation::gammaloop_provenance::*;
        use crate::utils::float_env::{FpControl, FpControlChange};
        let root = tempfile::tempdir().unwrap();
        let params = state(root.path(), None);
        let child = direct(&params);
        let config = group(child.clone());
        let change = FpControlChange {
            before: FpControl::IEEE_DEFAULT,
            after: FpControl::from_mxcsr(0x9fc0),
        };
        // Unknown provenance warns only once loading changed the environment.
        assert!(config.state_warnings(None).is_empty());
        let warnings = config.state_warnings(Some(&change));
        assert_eq!(warnings, child.state_warnings(Some(&change)));
        assert!(
            warnings[0].contains("compiler provenance unknown"),
            "{warnings:?}"
        );

        let revision = gammaloop_metadata::inspect(&params)
            .unwrap()
            .reader
            .metadata()
            .revision
            .clone();
        let provenance = StateProvenance {
            schema_version: PROVENANCE_SCHEMA_VERSION,
            state_revision: revision,
            recorded_at: "2026-12-22T00:00:00Z".into(),
            recorded_by: Recorder {
                tool: "test".into(),
                gammaboard_version: "0".into(),
                gammaboard_revision: None,
                os: "linux".into(),
                arch: "x86_64".into(),
            },
            compilers: vec![CompilerIdentity {
                command: "g++".into(),
                name: "gcc".into(),
                version: Some("12.2.0".into()),
                major: Some(12),
                version_line: "g++ (Debian 12.2.0-14) 12.2.0".into(),
            }],
            integrands: vec![IntegrandCompilation {
                process: "fixture".into(),
                integrand: "default".into(),
                backend: "c++".into(),
                compiler: Some("g++".into()),
                flags: vec!["-O3".into(), "-ffast-math".into()],
            }],
            libraries: LibraryScan::default(),
        };
        std::fs::write(
            root.path().join(PROVENANCE_FILE),
            serde_json::to_vec(&provenance).unwrap(),
        )
        .unwrap();
        for change in [None, Some(&change)] {
            let warnings = config.state_warnings(change);
            assert_eq!(warnings, child.state_warnings(change));
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("compiled by g++ (gcc 12.2.0) with -ffast-math"),
                "{warnings:?}"
            );
        }
        // The build report carries them even when the build itself fails.
        let missing = GammaLoopParams {
            state_folder: "/missing-grouped-gammaloop-state".into(),
            ..Default::default()
        };
        let (built, report) = group(direct(&missing)).build_with_report();
        assert!(built.is_err());
        assert!(report.warnings.is_empty());
        assert!(group(unit()).state_warnings(Some(&change)).is_empty());
    }

    /// A group builds its child inside its own observation, so what loading the
    /// child changed reaches the group's build report and warnings.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn grouped_builds_report_and_restore_what_loading_the_child_changed() {
        use crate::utils::float_env::tests::{load_fast_math_library, on_default_thread};
        use crate::utils::float_env::{FpControl, mxcsr};
        let root = tempfile::tempdir().unwrap();
        let child = direct(&state(root.path(), None));
        let build = |config: &EvaluatorConfig| {
            on_default_thread(|| {
                LEAF_BUILD_HOOK.with(|hook| hook.set(Some(load_fast_math_library)));
                let (built, report) = config.build_with_report();
                LEAF_BUILD_HOOK.with(|hook| hook.set(None));
                (built.is_ok(), report, mxcsr::read() & mxcsr::CONTROL)
            })
        };
        let (child_built, direct_report, _) = build(&child);
        let (built, report, restored) = build(&group(child.clone()));
        assert_eq!(built, child_built);
        assert_eq!(restored, mxcsr::DEFAULT & mxcsr::CONTROL);
        let change = report
            .float_environment_change
            .expect("the group's build observes the child's change");
        assert_eq!(change.before, FpControl::IEEE_DEFAULT);
        assert_eq!(
            change.after,
            FpControl::from_mxcsr(
                mxcsr::DEFAULT | mxcsr::FLUSH_TO_ZERO | mxcsr::DENORMALS_ARE_ZERO
            )
        );
        assert_eq!(Some(change), direct_report.float_environment_change);
        assert_eq!(report.warnings, direct_report.warnings);
        assert_eq!(report.warnings, child.state_warnings(Some(&change)));
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(
            report.warnings[0].contains("loading it changed the floating-point environment"),
            "{:?}",
            report.warnings
        );
    }
}
