use serde_json::Value;

use crate::Domain;
use crate::core::EngineError;
use crate::evaluation::{Batch, BatchTransform};
use crate::process_runtime::{BatchParams, build_process_worker_command, decode_process_batch};
use crate::process_worker::ProcessWorker;
use gammaboard_process::batch::{BatchCodec, JsonBatch, Layout};
use gammaboard_process::client;

use crate::ProcessConfig;

pub struct ProcessBatchTransform {
    worker: ProcessBatchTransformWorker,
}

impl ProcessBatchTransform {
    pub fn from_params(params: ProcessConfig, domain: &Domain) -> Result<Self, EngineError> {
        params.validate()?;
        Ok(Self {
            worker: ProcessBatchTransformWorker::spawn(&params, domain.clone())?,
        })
    }
}

impl BatchTransform for ProcessBatchTransform {
    fn apply(&mut self, batch: Batch) -> Result<Batch, EngineError> {
        self.worker.transform_batch(&batch)
    }
}

struct ProcessBatchTransformWorker {
    process: ProcessWorker,
    codec: BatchCodec,
}

impl ProcessBatchTransformWorker {
    fn spawn(params: &ProcessConfig, domain: Domain) -> Result<Self, EngineError> {
        let mut command = build_process_worker_command(
            &params.command,
            params.cwd.as_deref(),
            "batch_transform",
        )?;
        let process = ProcessWorker::spawn(
            &mut command,
            "process batch transform",
            params.shutdown_grace_seconds,
        )?;
        let codec = BatchCodec::new(domain).map_err(EngineError::build)?;
        let mut worker = Self { process, codec };
        worker.send_init(params.args.clone())?;
        Ok(worker)
    }

    fn send_init(&mut self, args: Value) -> Result<(), EngineError> {
        let response = self
            .process
            .request(
                "initialize",
                client::initialize("batch_transform", Some(self.codec.domain()), &args),
            )
            .map_err(EngineError::build)?;
        client::expect_ack(&response).map_err(EngineError::build)
    }

    fn transform_batch(&mut self, batch: &Batch) -> Result<Batch, EngineError> {
        let response = self
            .process
            .request(
                "transform_batch",
                BatchParams {
                    nr_samples: batch.len(),
                    batch: row_major_batch(batch),
                },
            )
            .map_err(EngineError::engine)?;
        decode_process_batch(response, batch.len(), &self.codec, "batch transform")
    }
}

/// The batch in the JSON representation, with explicit offsets and weights.
fn row_major_batch(batch: &Batch) -> JsonBatch {
    let mut json = JsonBatch::default();
    let (mut discrete_offsets, mut continuous_offsets) = (vec![0], vec![0]);
    let mut weights = Vec::with_capacity(batch.len());
    for point in batch.points() {
        json.xs_discrete_row_major
            .extend_from_slice(&point.discrete);
        discrete_offsets.push(json.xs_discrete_row_major.len());
        json.xs_continuous_row_major
            .extend_from_slice(&point.continuous);
        continuous_offsets.push(json.xs_continuous_row_major.len());
        weights.push(point.total_weight());
    }
    json.layout = Layout {
        xs_discrete_offsets: Some(discrete_offsets),
        xs_continuous_offsets: Some(continuous_offsets),
    };
    json.weights = Some(weights);
    json
}

#[cfg(test)]
mod tests {
    use super::{ProcessBatchTransform, ProcessConfig};
    use crate::Domain;
    use crate::evaluation::{Batch, BatchTransform, Point};
    use serde_json::json;

    #[test]
    fn process_batch_transform_transforms_batch() {
        let python =
            std::env::var("GAMMABOARD_TEST_PYTHON").unwrap_or_else(|_| "python3".to_string());
        let params = ProcessConfig {
            shutdown_grace_seconds: 30,
            command: vec![
                python,
                "-u".to_string(),
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/json_worker.py").to_string(),
                "transform".to_string(),
            ],
            cwd: None,
            args: json!({}),
        };
        let mut transform =
            ProcessBatchTransform::from_params(params, &Domain::continuous(2)).expect("transform");
        let batch = Batch::from_iter([
            Point::new(vec![0.25, 0.5], Vec::new(), 1.0),
            Point::new(vec![0.75, 1.0], Vec::new(), 2.0),
        ]);

        let transformed = transform.apply(batch).expect("transform batch");

        assert_eq!(transformed.points()[0].continuous, vec![0.5, 1.0]);
        assert_eq!(transformed.points()[1].continuous, vec![1.5, 2.0]);
        assert_eq!(transformed.weights(), vec![3.0, 6.0]);
    }
}
