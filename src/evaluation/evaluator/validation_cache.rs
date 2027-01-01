//! Small validation metadata, shared across requests; evaluator instances are never cached.
#[cfg(feature = "gammaloop")]
use crate::Domain;
use crate::{EngineError, EvaluatorConfig};
use gammaboard_gammaloop::config::GammaLoopParams;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ValidationResources(BTreeMap<PathBuf, String>);

impl ValidationResources {
    pub(crate) fn include(&mut self, evaluator: &EvaluatorConfig) -> Result<(), EngineError> {
        // A quotient reads its child's state.
        if let EvaluatorConfig::SymmetryQuotient { params } = evaluator {
            return self.include(params.child());
        }
        if let EvaluatorConfig::Gammaloop { params } = evaluator {
            if !params.preprocessing.read_only || !params.preprocessing.commands.is_empty() {
                return Ok(());
            }
            let path = state_path(params)?;
            if !self.0.contains_key(&path) {
                self.0.insert(path.clone(), fingerprint(&path)?);
            }
        }
        Ok(())
    }

    pub(crate) fn verify(&self) -> Result<(), EngineError> {
        for (path, expected) in &self.0 {
            if &fingerprint(path)? != expected {
                return Err(EngineError::invalid_input(
                    "evaluator state changed; review a fresh preview before applying",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn extend(&mut self, other: Self) -> Result<(), EngineError> {
        for (path, stamp) in other.0 {
            if self.0.get(&path).is_some_and(|old| old != &stamp) {
                return Err(EngineError::invalid_input(
                    "evaluator state changed during validation; retry",
                ));
            }
            self.0.insert(path, stamp);
        }
        Ok(())
    }
}

fn io_error(error: impl std::fmt::Display) -> EngineError {
    EngineError::build(format!("cannot inspect evaluator state: {error}"))
}

fn state_path(params: &GammaLoopParams) -> Result<PathBuf, EngineError> {
    crate::resources::resolve_resource_path(&params.state_folder)
        .map_err(io_error)?
        .canonicalize()
        .map_err(io_error)
}

/// Saved-state publication identity. Monte Carlo results do not change it.
fn fingerprint(root: &Path) -> Result<String, EngineError> {
    #[cfg(feature = "gammaloop")]
    {
        Ok(
            gammaloop_api::state_metadata::StateMetadataReader::open(root)
                .map_err(super::gammaloop_metadata::metadata_error)?
                .metadata()
                .revision
                .clone(),
        )
    }
    #[cfg(not(feature = "gammaloop"))]
    {
        let _ = root;
        Err(EngineError::build(
            "GammaLoop metadata requires the gammaloop feature",
        ))
    }
}

#[cfg(feature = "gammaloop")]
pub(super) fn resolve_domain(params: GammaLoopParams) -> Result<Domain, EngineError> {
    Ok(super::gammaloop_metadata::inspect(&params)?.domain.clone())
}
