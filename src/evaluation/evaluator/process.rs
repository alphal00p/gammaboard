use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::EngineError;
use crate::evaluation::{Batch, Evaluator};
use crate::process_runtime::{build_process_worker_command, default_process_args};
use crate::process_worker::{PROCESS_PROTOCOL, ProcessWorker};
use crate::utils::domain::Domain;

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
            descriptor.validate()?;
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
        request.validate(&self.descriptor())?;
        let mut inputs = pack_eval_inputs(batch, &self.worker.domain);
        let mut params = serde_json::json!({"nr_samples":batch.len(),"outputs":request,"encoding":self.worker.encoding});
        add_required_offsets(&mut params, &inputs);
        if request.observables {
            params["observable_weights"] = serde_json::json!(true);
            inputs.binary.extend(
                batch
                    .points()
                    .iter()
                    .flat_map(|point| point.total_weight().to_le_bytes()),
            );
        }
        let (response, binary) = self
            .worker
            .process
            .request_typed_with_binary::<crate::evaluation::wire::EvaluationResponse>(
                "evaluate",
                params,
                &inputs.binary,
            )
            .map_err(EngineError::eval)?;
        self.worker
            .decoder
            .decode(response, &binary, batch.len(), request, emit)
    }
}

struct PackedEvalInputs {
    binary: Vec<u8>,
    xs_discrete_offsets: Option<Vec<usize>>,
    xs_continuous_offsets: Option<Vec<usize>>,
}

/// Write coordinates directly into the wire block, discrete values first.
/// Fixed-width dimensions need no offsets; ragged dimensions retain them.
fn pack_eval_inputs(batch: &Batch, domain: &Domain) -> PackedEvalInputs {
    let elements: usize = batch
        .points()
        .iter()
        .map(|point| point.discrete.len() + point.continuous.len())
        .sum();
    let mut binary = Vec::with_capacity(elements * 8);
    let mut discrete_offsets = domain
        .fixed_discrete_depth()
        .is_none()
        .then(|| Vec::with_capacity(batch.len() + 1));
    let mut continuous_offsets = domain
        .fixed_continuous_dims()
        .is_none()
        .then(|| Vec::with_capacity(batch.len() + 1));
    if let Some(offsets) = &mut discrete_offsets {
        offsets.push(0);
    }
    for point in batch.points() {
        for value in &point.discrete {
            binary.extend_from_slice(&value.to_le_bytes());
        }
        if let Some(offsets) = &mut discrete_offsets {
            offsets.push(binary.len() / 8);
        }
    }
    let continuous_start = binary.len();
    if let Some(offsets) = &mut continuous_offsets {
        offsets.push(0);
    }
    for point in batch.points() {
        for value in &point.continuous {
            binary.extend_from_slice(&value.to_le_bytes());
        }
        if let Some(offsets) = &mut continuous_offsets {
            offsets.push((binary.len() - continuous_start) / 8);
        }
    }
    PackedEvalInputs {
        binary,
        xs_discrete_offsets: discrete_offsets,
        xs_continuous_offsets: continuous_offsets,
    }
}

fn add_required_offsets(params: &mut Value, inputs: &PackedEvalInputs) {
    if let Some(offsets) = &inputs.xs_discrete_offsets {
        params["xs_discrete_offsets"] = serde_json::json!(offsets);
    }
    if let Some(offsets) = &inputs.xs_continuous_offsets {
        params["xs_continuous_offsets"] = serde_json::json!(offsets);
    }
}

struct ProcessRuntimeWorker {
    process: ProcessWorker,
    domain: Domain,
    metadata: Value,
    descriptor: crate::EvaluatorDescriptor,
    encoding: String,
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
        let response = process.request("initialize", serde_json::json!({
            "protocol":PROCESS_PROTOCOL,"role":"evaluator","domain":params.domain,"args":params.process.args
        })).map_err(EngineError::build)?;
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
        descriptor.validate()?;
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
        let encodings = response
            .get("evaluation_encodings")
            .and_then(Value::as_array)
            .ok_or_else(|| EngineError::build("missing evaluation encodings"))?;
        let encoding = [crate::evaluation::wire::ENCODING, "json"]
            .into_iter()
            .find(|e| encodings.iter().any(|v| v.as_str() == Some(e)))
            .ok_or_else(|| EngineError::build("no supported evaluation encoding"))?
            .to_string();
        let decoder =
            crate::evaluation::wire::Decoder::with_schema(descriptor.observable_schema.clone());
        let metadata = Self::expect_ack(response).map_err(EngineError::build)?;
        Ok(Self {
            process,
            domain: descriptor.domain.clone(),
            metadata,
            descriptor,
            encoding,
            decoder,
        })
    }

    fn expect_ack(response: Value) -> Result<Value, String> {
        if response.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(response
                .get("metadata")
                .cloned()
                .unwrap_or_else(default_process_args));
        }
        Err("process worker initialize result missing ok=true".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{ProcessEvaluatorParams, ProcessRuntimeWorker};
    use crate::utils::domain::Domain;
    use crate::{Batch, Point};
    use serde_json::json;

    #[test]
    fn eval_input_pack_preserves_fixed_width_coordinates() {
        let batch = Batch::new(vec![
            Point::new(vec![0.5, 1.5], vec![0, 1], 1.0),
            Point::new(vec![2.5, 3.5], vec![2, 3], 1.0),
        ]);
        let inputs = super::pack_eval_inputs(&batch, &Domain::rectangular(2, 2));
        assert!(inputs.xs_discrete_offsets.is_none());
        assert!(inputs.xs_continuous_offsets.is_none());
        let packed = inputs.binary;
        // 4 i64 + 4 f64 = 64 bytes; discrete block first.
        assert_eq!(packed.len(), 4 * 8 + 4 * 8);
        assert_eq!(&packed[0..8], &0_i64.to_le_bytes());
        assert_eq!(&packed[24..32], &3_i64.to_le_bytes());
        assert_eq!(&packed[32..40], &0.5_f64.to_le_bytes());
    }

    #[test]
    fn eval_offsets_are_omitted_only_for_fixed_domain_dimensions() {
        let batch = Batch::new(vec![
            Point::new(vec![0.5], vec![0], 1.0),
            Point::new(vec![1.5, 2.5], vec![1, 1], 1.0),
        ]);
        let ragged_domain = Domain::discrete(
            None,
            [
                crate::utils::domain::DomainBranch {
                    index: 0,
                    domain: Box::new(Domain::continuous(1)),
                },
                crate::utils::domain::DomainBranch {
                    index: 1,
                    domain: Box::new(Domain::rectangular(2, 1)),
                },
            ],
        );
        let mut ragged_params = json!({});
        let inputs = super::pack_eval_inputs(&batch, &ragged_domain);
        super::add_required_offsets(&mut ragged_params, &inputs);
        assert_eq!(
            ragged_params,
            json!({
                "xs_discrete_offsets": [0, 1, 3],
                "xs_continuous_offsets": [0, 1, 3],
            })
        );
    }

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

    #[test]
    fn process_evaluator_initialize_metadata_defaults_to_empty_object() {
        let metadata = ProcessRuntimeWorker::expect_ack(json!({"ok": true}))
            .expect("initialize ack should parse");
        assert_eq!(metadata, json!({}));
    }

    #[test]
    fn process_evaluator_initialize_metadata_roundtrips() {
        let metadata = json!({"space": "momentum", "loop_count": 2});
        let parsed = ProcessRuntimeWorker::expect_ack(json!({
            "ok": true,
            "metadata": metadata,
        }))
        .expect("initialize ack should parse");
        assert_eq!(parsed, metadata);
    }
}
