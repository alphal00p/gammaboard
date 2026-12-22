//! Data-only discovery. No evaluator, symbolic archive, or native library is loaded.
//!
//! Describing runtime overrides can initialize Symbolica. Unlicensed Symbolica
//! admits one thread per Unix user and aborts the process when another one of
//! that user's processes holds it, so activate the license before [`inspect`].
use crate::Error;
use crate::config::{BoundObservableComponent, GammaLoopParams};
use gammaboard_process::{Domain, DomainBranch, EvaluatorDescriptor};
use gammaloop_api::{
    state::ProcessRef,
    state_metadata::{CoordinateSpace, DescribeRequest, IntegrandDescription, StateMetadataReader},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
};

// gammaloop-api keeps its manifest version private. The fresh-state regression
// below checks this value against a state saved by the pinned dependency.
pub const STATE_FORMAT_VERSION: u32 = 28;

#[derive(Debug, Clone)]
pub struct Description {
    pub path: PathBuf,
    pub reader: StateMetadataReader,
    pub integrand: IntegrandDescription,
    pub domain: Domain,
}

// Whether GammaLoop and FeynKit types serialize their defaults is a process-global
// policy, and describing or saving a state on another thread switches it. Each
// helper below holds the policy for one serialization, so its output is
// independent of that timing. The policy guard is not reentrant: neither `value`
// nor a caller may hold one.

/// `value` as JSON with every default spelled out.
///
/// Use this for whatever is deserialized again, such as observable definitions
/// and schemas: some FeynKit fields omit their defaults without accepting their
/// absence, for example a particle quantity's `pdgs = []`.
pub fn to_value_with_defaults<T: serde::Serialize + ?Sized>(
    value: &T,
) -> serde_json::Result<Value> {
    let _defaults = gammalooprs::utils::serde_utils::ShowDefaultsGuard::new(true);
    serde_json::to_value(value)
}

/// [`to_value_with_defaults`] as JSON bytes, for content hashes.
pub fn to_vec_with_defaults<T: serde::Serialize + ?Sized>(
    value: &T,
) -> serde_json::Result<Vec<u8>> {
    let _defaults = gammalooprs::utils::serde_utils::ShowDefaultsGuard::new(true);
    serde_json::to_vec(value)
}

/// `value` as JSON without the defaults of GammaLoop types, for compact display
/// and audit metadata that is never deserialized into those types again.
pub fn to_value_without_defaults<T: serde::Serialize + ?Sized>(
    value: &T,
) -> serde_json::Result<Value> {
    let _defaults = gammalooprs::utils::serde_utils::ShowDefaultsGuard::new(false);
    serde_json::to_value(value)
}

pub fn error(error: impl std::fmt::Display) -> Error {
    Error::build(format!("GammaLoop metadata: {error}"))
}

pub fn metadata_error(error: gammaloop_api::state_metadata::MetadataError) -> Error {
    if matches!(error, gammaloop_api::state_metadata::MetadataError::Missing) {
        return Error::build(format!(
            "GammaLoop metadata: {error}. Generate a fresh state with the pinned GammaLoop helper, including its metadata sidecars."
        ));
    }
    self::error(error)
}

impl Description {
    pub fn read(params: &GammaLoopParams) -> Result<Self, Error> {
        if !params.preprocessing.read_only {
            return Err(error(
                "writable preprocessing requires explicit state preparation",
            ));
        }
        if params.momentum_space && params.reference_gaussian.is_some() {
            return Err(error("reference_gaussian requires x-space evaluation"));
        }
        let path = params.state_folder.canonicalize().map_err(error)?;
        let reader = StateMetadataReader::open(&path).map_err(metadata_error)?;
        if reader.metadata().state_format_version != STATE_FORMAT_VERSION {
            return Err(error(format!(
                "state format {} is incompatible with the pinned GammaLoop ({STATE_FORMAT_VERSION})",
                reader.metadata().state_format_version
            )));
        }
        let mut request = DescribeRequest {
            integrand_name: params.integrand_name.clone(),
            graph_groups: params.graph_groups.clone(),
            coordinate_space: if params.momentum_space {
                CoordinateSpace::MomentumSpace
            } else {
                CoordinateSpace::XSpace
            },
            preprocessing_commands: params.preprocessing.commands.clone(),
            overrides: params.runtime_overrides.clone(),
            ..Default::default()
        };
        match &params.process_id {
            Some(ProcessRef::Id(id)) => request.process_id = Some(*id),
            Some(ProcessRef::Name(name)) => request.process_name = Some(name.clone()),
            Some(ProcessRef::Unqualified(value)) => {
                let id = value
                    .parse::<usize>()
                    .ok()
                    .filter(|id| reader.metadata().processes.iter().any(|p| p.id == *id));
                let named = reader.metadata().processes.iter().any(|p| p.name == *value);
                match (id, named) {
                    (Some(_), true) => {
                        return Err(error(format!(
                            "ambiguous process reference '{value}'; use '#{value}' or 'name:{value}'"
                        )));
                    }
                    (Some(id), false) => request.process_id = Some(id),
                    _ => request.process_name = Some(value.clone()),
                }
            }
            None => (),
        }
        let mut integrand = reader
            .describe_integrand(&request)
            .map_err(metadata_error)?;
        if params.use_f128 {
            use gammalooprs::settings::runtime::{Precision, StabilityLevelSetting};
            let mut levels: Vec<StabilityLevelSetting> =
                serde_json::from_value(integrand.effective_settings["stability"]["levels"].clone())
                    .map_err(error)?;
            levels.retain(|level| level.precision != Precision::Double);
            if levels.is_empty() {
                levels.push(StabilityLevelSetting::default_quad());
            }
            if request.overrides.is_null() {
                request.overrides = json!({});
            }
            if request.overrides.get("stability").is_none() {
                request.overrides["stability"] = json!({});
            }
            request.overrides["stability"]["levels"] = json!(levels);
            integrand = reader
                .describe_integrand(&request)
                .map_err(metadata_error)?;
        }
        let domain = domain(&integrand.domain)?;
        reader.ensure_current().map_err(metadata_error)?;
        Ok(Self {
            path,
            reader,
            integrand,
            domain,
        })
    }

    /// Binds the configured observable components against the saved definition.
    /// This runs at configuration time and again when a worker loads the state, so
    /// labels and indices are checked before a run starts and evaluation only
    /// uses canonical indices.
    pub fn observable_components(
        &self,
        params: &GammaLoopParams,
    ) -> Result<Vec<(String, BoundObservableComponent)>, Error> {
        params.validate_outputs().map_err(error)?;
        if params.observable_components.is_empty() {
            return Ok(Vec::new());
        }
        if params.reference_gaussian.is_some() {
            return Err(error(
                "observable components are unavailable with reference_gaussian, which forbids native observables",
            ));
        }
        let observables = self.integrand.observables.as_ref().ok_or_else(|| {
            error("observable components require observables configured on the integrand")
        })?;
        if !self.integrand.output.supports_observable_accumulation {
            return Err(error(
                "observable components require native observable accumulation",
            ));
        }
        params
            .observable_components
            .iter()
            .map(|(name, component)| {
                component
                    .bind(name, &observables.definition)
                    .map(|bound| (name.clone(), bound))
                    .map_err(error)
            })
            .collect()
    }

    pub fn descriptor(&self, params: &GammaLoopParams) -> Result<EvaluatorDescriptor, Error> {
        let components = self.observable_components(params)?;
        let mut descriptor = EvaluatorDescriptor {
            scalar_projection: Some(params.training_projection.clone()),
            ..EvaluatorDescriptor::values(self.domain.clone(), ["real", "imag"])
        };
        use gammaloop_api::state_metadata::OutputComponent;
        descriptor.components = self
            .integrand
            .output
            .components
            .iter()
            .filter_map(|component| match component {
                OutputComponent::Real => Some("real".into()),
                OutputComponent::Imag => Some("imag".into()),
                OutputComponent::AbsoluteReal | OutputComponent::AbsoluteImag => None,
            })
            .chain(components.into_iter().map(|(name, _)| name))
            .collect();
        descriptor.observables = self.integrand.output.supports_observable_accumulation;
        descriptor.details = self.integrand.output.supports_details;
        descriptor.diagnostics = self.integrand.output.supports_diagnostics;
        descriptor.observable_schema = self
            .integrand
            .observables
            .as_ref()
            .map(|o| to_value_with_defaults(&o.definition))
            .transpose()
            .map_err(error)?;
        descriptor.validate().map_err(error)?;
        Ok(descriptor)
    }

    pub fn metadata(&self, params: &GammaLoopParams) -> Value {
        let mut value = to_value_without_defaults(&self.integrand).expect("data-only metadata");
        let object = value.as_object_mut().expect("metadata object");
        object.insert("kind".into(), json!("gammaloop"));
        object.insert("integrand_kind".into(), json!(self.integrand.kind));
        object.insert("state_folder".into(), json!(self.path));
        object.insert("model".into(), json!(self.reader.metadata().model));
        object.insert(
            "state_format_version".into(),
            json!(self.reader.metadata().state_format_version),
        );
        object.insert("momentum_space".into(), json!(params.momentum_space));
        object.insert(
            "coordinate_space".into(),
            json!(if params.momentum_space {
                "momentum_space"
            } else {
                "x_space"
            }),
        );
        object.insert("domain_axes".into(), json!(self.integrand.domain.axes()));
        object.insert("graph_groups".into(), json!(params.graph_groups));
        object.insert(
            "sampling".into(),
            self.integrand.effective_settings["sampling"].clone(),
        );
        if let Some(reference) = &params.reference_gaussian {
            object.insert("reference_gaussian".into(), json!(reference));
        }
        // Recorded only when set, so default metadata stays unchanged.
        if params.reject_flagged_rows {
            object.insert("reject_flagged_rows".into(), json!(true));
        }
        if params.zero_flagged_rows {
            object.insert("zero_flagged_rows".into(), json!(true));
        }
        value
    }
}

pub fn domain(source: &gammaloop_api::state_metadata::SamplingDomain) -> Result<Domain, Error> {
    fn leaf(branch: &gammaloop_api::state_metadata::DomainBranch) -> Domain {
        let mut domain = Domain::continuous(branch.continuous_dimensions);
        if let Some(count) = branch.channel_count {
            domain = Domain::discrete(
                Some("channel".into()),
                (0..count).map(|i| DomainBranch::new(i, domain.clone())),
            );
        }
        if let Some(count) = branch.orientation_count {
            domain = Domain::discrete(
                Some("orientation".into()),
                (0..count).map(|i| DomainBranch::new(i, domain.clone())),
            );
        }
        domain
    }
    let domain = if source
        .axes()
        .first()
        .is_some_and(|axis| *axis == gammaloop_api::state_metadata::SamplingAxis::GraphGroup)
    {
        Domain::discrete(
            Some("graph_group".into()),
            source
                .branches()
                .iter()
                .map(|branch| {
                    branch
                        .local_group
                        .map(|i| DomainBranch::new(i.0, leaf(branch)))
                        .ok_or_else(|| error("missing local graph-group index"))
                })
                .collect::<Result<Vec<_>, _>>()?,
        )
    } else {
        if source.branches().len() != 1 {
            return Err(error("ambiguous continuous sampling domain"));
        }
        leaf(&source.branches()[0])
    };
    domain.validate().map_err(error)?;
    Ok(domain)
}

type Slot = Arc<Mutex<Option<Arc<Description>>>>;
static CACHE: LazyLock<Mutex<BTreeMap<String, Slot>>> = LazyLock::new(Mutex::default);

pub fn inspect(params: &GammaLoopParams) -> Result<Arc<Description>, Error> {
    params.validate_outputs().map_err(error)?;
    let mut params = params.clone();
    params.state_folder = params.state_folder.canonicalize().map_err(error)?;
    let key = serde_json::to_string(&params).map_err(error)?;
    let slot = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = cache.get(&key) {
            slot.clone()
        } else {
            if cache.len() >= 64
                && let Some(old) = cache
                    .iter()
                    .find(|(_, slot)| Arc::strong_count(slot) == 1)
                    .map(|(key, _)| key.clone())
            {
                cache.remove(&old);
            }
            let slot = Slot::default();
            if cache.len() < 64 {
                cache.insert(key, slot.clone());
            }
            slot
        }
    };
    let mut cached = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(description) = cached.as_ref() {
        match description.reader.ensure_current() {
            Ok(()) => return Ok(description.clone()),
            Err(gammaloop_api::state_metadata::MetadataError::RevisionMismatch) => (),
            Err(e) => return Err(metadata_error(e)),
        }
    }
    *cached = None;
    let description = Arc::new(Description::read(&params)?);
    *cached = Some(description.clone());
    Ok(description)
}
