//! Observable definitions, sparse contributions and statistics, independent of GammaLoop.
pub use feynkit_observables::*;

use crate::EngineError;
use serde::{Deserialize, Serialize};

/// One complete draw, already weighted by the sampler and materializer.
/// The definition is shared in memory and negotiated once on the process wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleContribution {
    pub definition: ObservableBundleDefinition,
    pub sample: ObservableSample,
}

/// Sparse independent-draw moments. Dense storage is allocated only by a receiver.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchContribution {
    pub definition: ObservableBundleDefinition,
    #[serde(with = "delta_bytes")]
    pub delta: ObservableBatchDelta,
}

impl BatchContribution {
    /// A rejected delta names the inconsistent histogram entries, with FeynKit's
    /// message as the cause; see [`super::observable_diagnostics`].
    pub fn validate(&self) -> Result<(), EngineError> {
        self.delta
            .validate(&self.definition)
            .map_err(|error| self.rejected(error))
    }
    /// Entries of the delta that FeynKit's raw-versus-centered checks reject.
    pub fn inconsistencies(&self) -> Vec<super::observable_diagnostics::MomentInconsistency> {
        super::observable_diagnostics::diagnose(&self.definition, &self.delta)
    }
    /// Maps a FeynKit error about this delta to an engine error that locates it.
    pub(crate) fn rejected(&self, error: ObservableError) -> EngineError {
        observable_error(super::observable_diagnostics::diagnose_error(
            &self.definition,
            &self.delta,
            error,
        ))
    }
    pub fn snapshot(&self) -> Result<ObservableSnapshotBundle, EngineError> {
        let mut receiver = self.definition.accumulator();
        receiver
            .merge_delta(&self.delta)
            .map_err(|error| self.rejected(error))?;
        Ok(receiver.snapshot_bundle())
    }
    pub fn merge_into(&self, snapshot: &mut ObservableSnapshotBundle) -> Result<(), EngineError> {
        let mut receiver = if snapshot.definition.is_none() && snapshot.histograms.is_empty() {
            self.definition.accumulator()
        } else {
            snapshot
                .clone()
                .into_accumulator_bundle()
                .map_err(observable_error)?
        };
        receiver
            .merge_delta(&self.delta)
            .map_err(|error| self.rejected(error))?;
        *snapshot = receiver.snapshot_bundle();
        Ok(())
    }
}

pub(crate) fn observable_error(error: impl std::fmt::Display) -> EngineError {
    EngineError::eval(format!("observables: {error}"))
}

pub(crate) mod delta_bytes {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        delta: &ObservableBatchDelta,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let bytes = delta.to_bytes().map_err(serde::ser::Error::custom)?;
        serializer.serialize_bytes(&bytes)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ObservableBatchDelta, D::Error> {
        // serde_bytes is unnecessary: accept both the JSON byte array and binary byte strings.
        struct Bytes;
        impl<'de> serde::de::Visitor<'de> for Bytes {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("observable delta bytes")
            }
            fn visit_bytes<E: serde::de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
                Ok(bytes.to_vec())
            }
            fn visit_byte_buf<E: serde::de::Error>(self, bytes: Vec<u8>) -> Result<Self::Value, E> {
                Ok(bytes)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut bytes = Vec::new();
                while let Some(byte) = seq.next_element()? {
                    bytes.push(byte);
                }
                Ok(bytes)
            }
        }
        let bytes = deserializer.deserialize_byte_buf(Bytes)?;
        ObservableBatchDelta::from_bytes(&bytes).map_err(serde::de::Error::custom)
    }
}
