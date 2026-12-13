//! GammaLoop state inspection for the in-process backend. The reader lives in
//! the worker crate; this resolves resource paths and activates Symbolica first.
pub(super) use gammaboard_gammaloop::metadata::*;

use super::gammaloop_config::GammaLoopParams;
use crate::{EngineError, EvaluatorDescriptor};
use std::sync::Arc;
// The tests below reach these through `use super::*`.
#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::{Domain, DomainBranch},
    gammaloop_api::state::ProcessRef,
    gammaloop_api::state_metadata::{
        CoordinateSpace, DescribeRequest, IntegrandDescription, StateMetadataReader,
    },
    serde_json::{Value, json},
    std::{collections::BTreeMap, path::PathBuf},
};

pub(super) fn inspect(params: &GammaLoopParams) -> Result<Arc<Description>, EngineError> {
    let mut params = params.clone();
    params.state_folder =
        crate::resources::resolve_resource_path(&params.state_folder).map_err(error)?;
    // Describing runtime overrides can initialize Symbolica. Unlicensed Symbolica
    // admits one thread per Unix user and aborts the process when another one of
    // that user's processes holds it, so a controller must not run it unlicensed.
    crate::activate_symbolica_oem_license().map_err(error)?;
    Ok(gammaboard_gammaloop::metadata::inspect(&params)?)
}

pub(super) fn descriptor(
    description: &Description,
    params: &GammaLoopParams,
) -> Result<EvaluatorDescriptor, EngineError> {
    Ok(host_descriptor(description.descriptor(params)?))
}

/// The worker crate describes itself with the process SDK's descriptor.
pub(super) fn host_descriptor(
    descriptor: gammaboard_process::EvaluatorDescriptor,
) -> EvaluatorDescriptor {
    EvaluatorDescriptor {
        domain: descriptor.domain,
        components: descriptor.components,
        observables: descriptor.observables,
        details: descriptor.details,
        diagnostics: descriptor.diagnostics,
        scalar_projection: descriptor.scalar_projection.map(Into::into),
        observable_schema: descriptor.observable_schema,
    }
}

#[cfg(test)]
mod tests;
