use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Domain;
use crate::core::EngineError;
use crate::evaluation::{Batch, Evaluator};
use crate::process_runtime::{build_process_worker_command, default_process_args};
use crate::process_worker::ProcessWorker;
use gammaboard_process::batch::{BatchCodec, Layout, Row, Weights};
use gammaboard_process::client;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessEvaluatorParams {
    #[serde(flatten)]
    pub process: crate::ProcessConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<Domain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<crate::EvaluatorDescriptor>,
}

impl ProcessEvaluatorParams {
    pub(crate) fn resolve_descriptor(&self) -> Result<crate::EvaluatorDescriptor, EngineError> {
        if let Some(descriptor) = &self.descriptor {
            descriptor.validate().map_err(EngineError::build)?;
            if self
                .domain
                .as_ref()
                .is_some_and(|domain| domain != &descriptor.domain)
            {
                return Err(EngineError::build(
                    "configured domain differs from descriptor domain",
                ));
            }
            return Ok(descriptor.clone());
        }
        Ok(ProcessEvaluator::from_params(self.clone())?.descriptor())
    }
}

pub struct ProcessEvaluator {
    worker: ProcessRuntimeWorker,
}

impl ProcessEvaluator {
    pub fn from_params(params: ProcessEvaluatorParams) -> Result<Self, EngineError> {
        params.process.validate()?;
        Ok(Self {
            worker: ProcessRuntimeWorker::spawn(&params)?,
        })
    }
}

impl Evaluator for ProcessEvaluator {
    fn descriptor(&self) -> crate::EvaluatorDescriptor {
        self.worker.descriptor.clone()
    }

    fn metadata(&self) -> Value {
        self.worker.metadata.clone()
    }

    fn diagnostics(&mut self) -> Value {
        match self
            .worker
            .process
            .request("diagnostics", serde_json::json!({}))
        {
            Ok(response) => response.get("diagnostics").cloned().unwrap_or_else(
                || serde_json::json!({"error": "process evaluator response missing 'diagnostics'"}),
            ),
            Err(error) => serde_json::json!({"error": error}),
        }
    }

    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &crate::EvaluationRequest,
        emit: &mut dyn FnMut(crate::SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        request
            .validate(&self.worker.descriptor)
            .map_err(EngineError::invalid_input)?;
        let weights = if request.observables {
            Weights::Observable
        } else {
            Weights::Unit
        };
        // The encoder walks the rows several times; multiply the weight
        // factors once, and only when the weights are sent.
        let totals: Vec<f64> = if request.observables {
            batch
                .points()
                .iter()
                .map(|point| point.total_weight())
                .collect()
        } else {
            Vec::new()
        };
        let rows = batch.points().iter().enumerate().map(|(index, point)| Row {
            discrete: &point.discrete,
            continuous: &point.continuous,
            weight: totals.get(index).copied().unwrap_or(1.0),
        });
        let (layout, inputs) = self.worker.codec.encode_rows(rows, weights);
        let params = EvaluateParams {
            nr_samples: batch.len(),
            outputs: request,
            observable_weights: request.observables,
            layout,
        };
        let (response, binary) = self
            .worker
            .process
            .request_typed_with_binary::<crate::evaluation::wire::EvaluationResponse>(
                "evaluate", &params, &inputs,
            )
            .map_err(EngineError::eval)?;
        self.worker
            .decoder
            .decode(response, &binary, batch.len(), request, emit)
    }
}

/// The parameters of one `evaluate` request; the coordinates travel as binary.
#[derive(Serialize)]
struct EvaluateParams<'a> {
    nr_samples: usize,
    outputs: &'a crate::EvaluationRequest,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    observable_weights: bool,
    #[serde(flatten)]
    layout: Layout,
}

struct ProcessRuntimeWorker {
    process: ProcessWorker,
    codec: BatchCodec,
    metadata: Value,
    descriptor: crate::EvaluatorDescriptor,
    decoder: crate::evaluation::wire::Decoder,
}

impl ProcessRuntimeWorker {
    fn spawn(params: &ProcessEvaluatorParams) -> Result<Self, EngineError> {
        let mut command = build_process_worker_command(
            &params.process.command,
            params.process.cwd.as_deref(),
            "evaluator",
        )?;
        let mut process = ProcessWorker::spawn(
            &mut command,
            "process evaluator",
            params.process.shutdown_grace_seconds,
        )?;
        let response = process
            .request(
                "initialize",
                client::initialize("evaluator", params.domain.as_ref(), &params.process.args),
            )
            .map_err(EngineError::build)?;
        let protocol = response.get("evaluation_protocol").and_then(Value::as_str);
        if protocol != Some(crate::evaluation::contract::EVALUATION_PROTOCOL) {
            return Err(EngineError::build(format!(
                "unsupported or missing evaluation contract {protocol:?}; expected {}",
                crate::evaluation::contract::EVALUATION_PROTOCOL
            )));
        }
        let descriptor: crate::EvaluatorDescriptor = serde_json::from_value(
            response
                .get("descriptor")
                .cloned()
                .ok_or_else(|| EngineError::build("missing evaluator descriptor"))?,
        )
        .map_err(|e| EngineError::build(e.to_string()))?;
        descriptor.validate().map_err(EngineError::build)?;
        if params
            .domain
            .as_ref()
            .is_some_and(|d| d != &descriptor.domain)
        {
            return Err(EngineError::build(
                "configured domain differs from discovered domain",
            ));
        }
        if params.descriptor.as_ref().is_some_and(|d| d != &descriptor) {
            return Err(EngineError::build(
                "worker descriptor differs from configured descriptor",
            ));
        }
        let decoder =
            crate::evaluation::wire::Decoder::with_schema(descriptor.observable_schema.clone());
        client::expect_ack(&response).map_err(EngineError::build)?;
        let metadata = response
            .get("metadata")
            .cloned()
            .unwrap_or_else(default_process_args);
        Ok(Self {
            process,
            codec: BatchCodec::new(descriptor.domain.clone()).map_err(EngineError::build)?,
            metadata,
            descriptor,
            decoder,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ProcessEvaluatorParams;
    use serde_json::json;

    #[test]
    fn process_evaluator_deserializes_command_and_args() {
        let params = toml::from_str::<ProcessEvaluatorParams>(
            r#"
command = ["python", "-u", "worker.py"]
cwd = "$resources"
domain = { rectangular = { discrete_cardinalities = [2, 3], continuous_dims = 2 } }
args = { scale = 1.0 }
"#,
        )
        .expect("process scalar config should parse");

        assert_eq!(params.process.command, ["python", "-u", "worker.py"]);
        assert_eq!(params.process.cwd.as_deref(), Some("$resources"));
        assert_eq!(
            params.domain.as_ref().unwrap().fixed_rectangular_dims(),
            Some((2, 2))
        );
        assert_eq!(
            params
                .domain
                .as_ref()
                .unwrap()
                .fixed_discrete_cardinalities(),
            Some(vec![2, 3])
        );
        assert!(
            params.descriptor.is_none(),
            "omitted descriptor selects discovery"
        );
        assert!(params.process.args.is_object());
    }

    #[test]
    fn process_evaluator_rejects_fixed_output_configuration() {
        let error = serde_json::from_value::<ProcessEvaluatorParams>(json!({
            "command":["worker"], "output":{"kind":"values","components":["value"]}
        }))
        .unwrap_err();
        assert!(error.to_string().contains("output"));
    }

    #[test]
    fn process_evaluator_deserializes_inhomogeneous_domain() {
        let params = toml::from_str::<ProcessEvaluatorParams>(
            r#"
command = ["worker"]
domain = { discrete = { axis_label = "d0", branches = [
  { index = 0, domain = { rectangular = { discrete_cardinalities = [], continuous_dims = 3 } } },
  { index = 1, domain = { discrete = { axis_label = "d1", branches = [
    { index = 0, domain = { rectangular = { discrete_cardinalities = [], continuous_dims = 1 } } },
    { index = 1, domain = { rectangular = { discrete_cardinalities = [5], continuous_dims = 5 } } },
  ] } } },
] } }
"#,
        )
        .expect("process evaluator config should parse inhomogeneous domain");

        assert_eq!(
            params.domain.as_ref().unwrap().fixed_rectangular_dims(),
            None
        );
    }
}
