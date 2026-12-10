//! Versions of persisted contracts, independent of the package release number.
use serde::{Deserialize, Deserializer};

/// Database schema; checkpoint and queue formats have independent versions.
pub const DATABASE_MODEL_VERSION: u32 = 22;

pub const MODEL_VERSION: u32 = 10;
/// `gb run performance` interval and `--since` history exports.
pub const PERFORMANCE_SCHEMA_VERSION: u32 = 2;
pub const PERFORMANCE_HISTORY_SCHEMA_VERSION: u32 = 3;
/// Queue packet tags; the tag also records whether evaluators may prefetch the packet.
pub(crate) const GUIDED_QUEUE_MAGIC: &[u8; 4] = b"GBQ\x05";
pub(crate) const QUEUE_MAGIC: &[u8; 4] = b"GBQ\x04";

pub(crate) fn deserialize_model_version<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let version = u32::deserialize(deserializer)?;
    if version != MODEL_VERSION {
        return Err(serde::de::Error::custom(format!(
            "unsupported persisted model version {version}; expected {MODEL_VERSION}"
        )));
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_work_rejects_untagged_and_future_payloads() {
        use crate::{Batch, LatentBatch, Point};
        let work = LatentBatch::from_batch(&Batch::from_iter([Point::new(vec![0.5], vec![], 1.0)]))
            .for_evaluation(crate::AccumulatorConfig::scalar());
        let mut bytes = work.to_bytes().unwrap();
        assert_eq!(
            crate::core::EvaluationBatch::from_bytes(&bytes).unwrap(),
            work
        );
        assert!(crate::core::EvaluationBatch::from_bytes(&bytes[QUEUE_MAGIC.len()..]).is_err());
        bytes[3] = 99;
        assert!(crate::core::EvaluationBatch::from_bytes(&bytes).is_err());
    }

    #[test]
    fn queue_packet_tag_records_the_prefetch_flag() {
        use crate::{Batch, LatentBatch, Point};
        let mut work =
            LatentBatch::from_batch(&Batch::from_iter([Point::new(vec![0.5], vec![], 1.0)]))
                .for_evaluation(crate::AccumulatorConfig::scalar());
        let regular = work.to_bytes().unwrap();
        assert!(regular.starts_with(QUEUE_MAGIC));
        assert!(
            crate::core::EvaluationBatch::from_bytes(&regular)
                .unwrap()
                .allow_prefetch
        );
        work.allow_prefetch = false;
        let guided = work.to_bytes().unwrap();
        assert!(guided.starts_with(GUIDED_QUEUE_MAGIC));
        assert_eq!(
            crate::core::EvaluationBatch::from_bytes(&guided).unwrap(),
            work
        );
        assert_eq!(&guided[4..], &regular[4..]);
    }

    #[test]
    fn persisted_version_is_required_and_checked() {
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(deserialize_with = "deserialize_model_version")]
            format_version: u32,
        }
        assert_eq!(
            serde_json::from_value::<Envelope>(
                serde_json::json!({"format_version": MODEL_VERSION})
            )
            .unwrap()
            .format_version,
            MODEL_VERSION
        );
        for value in ["{}", "{\"format_version\":0}", "{\"format_version\":99}"] {
            assert!(serde_json::from_str::<Envelope>(value).is_err());
        }
    }
}
