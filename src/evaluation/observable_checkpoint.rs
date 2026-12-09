//! Complete statistics-only receiver checkpoints with shared immutable definitions.
use super::observables::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::{LazyLock, Mutex},
};

static DEFINITIONS: LazyLock<Mutex<VecDeque<(String, ObservableBundleDefinition)>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

fn definition<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ObservableBundleDefinition, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let key = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&value).map_err(serde::de::Error::custom)?)
    );
    {
        let mut cache = DEFINITIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = cache.iter().position(|(id, _)| id == &key) {
            let entry = cache.remove(index).unwrap();
            let result = entry.1.clone();
            cache.push_front(entry);
            return Ok(result);
        }
    }
    let result: ObservableBundleDefinition =
        serde_json::from_value(value).map_err(serde::de::Error::custom)?;
    let mut cache = DEFINITIONS.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(id, _)| id != &key);
    cache.push_front((key, result.clone()));
    cache.truncate(32);
    Ok(result)
}

pub(crate) struct ReceiverView<'a>(pub &'a ObservableAccumulatorBundle);
impl Serialize for ReceiverView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ObservableReceiver", 3)?;
        let definition = self
            .0
            .definition
            .as_ref()
            .ok_or_else(|| serde::ser::Error::custom("receiver has no definition"))?;
        state.serialize_field("definition_id", &definition.id())?;
        state.serialize_field("definition", definition)?;
        state.serialize_field(
            "statistics",
            &self
                .0
                .statistics_view()
                .map_err(serde::ser::Error::custom)?,
        )?;
        state.end()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SavedReceiver {
    #[serde(deserialize_with = "definition")]
    definition: ObservableBundleDefinition,
    definition_id: ObservableDefinitionId,
    statistics: ObservableStatisticsSnapshot,
}
impl SavedReceiver {
    pub(crate) fn restore(self) -> Result<ObservableAccumulatorBundle, crate::EngineError> {
        if self.definition_id != self.definition.id() {
            return Err(observable_error("checkpoint definition identity mismatch"));
        }
        self.statistics
            .restore(&self.definition)
            .map_err(observable_error)
    }
}
