//! Shared contract for derived dashboard data. Cache rows never own scientific data.
use crate::api::ApiError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) mod observables;
pub(super) mod performance;
pub(super) mod task;

pub(super) const VERSION: i32 = 7;
pub(crate) mod polling;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Performance,
    Observables,
    Estimates,
    Diagnostics,
    Configuration,
    Scheduling,
}

impl Kind {
    pub(super) fn require_merge(self) -> Result<(), ApiError> {
        match self {
            Self::Performance | Self::Observables | Self::Estimates | Self::Diagnostics => Ok(()),
            Self::Configuration | Self::Scheduling => Err(ApiError::BadRequest(format!(
                "{self:?} does not support campaign combination"
            ))),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Scope {
    Run { run_id: i32 },
    Task { run_id: i32, task_id: String },
    Children { run_ids: Vec<i32> },
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Metadata {
    pub kind: Kind,
    pub version: i32,
    pub scope: Scope,
    pub revision: String,
    pub recorded_until_ms: Option<i64>,
    pub poll_after_ms: Option<u64>,
    pub sources: usize,
    pub published_sources: usize,
}

pub(super) fn revision(value: &impl Serialize) -> String {
    format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(VERSION, value)).expect("resource identity is serializable")
        )
    )
}

pub(crate) use crate::performance::Combine;

pub(super) fn encode(value: &impl Serialize) -> Result<Value, ApiError> {
    serde_json::to_value(value).map_err(|error| ApiError::Internal(error.to_string()))
}
pub(super) fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|error| ApiError::Internal(error.to_string()))
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "symbolica"))]
mod observables_tests;

#[cfg(all(test, feature = "symbolica"))]
mod retention_tests;
