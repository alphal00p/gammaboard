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
        let flag = self.worker.weights.request_flag(request);
        let (layout, inputs) = encode_inputs(&self.worker.codec, batch, flag.is_some())?;
        let params = EvaluateParams {
            nr_samples: batch.len(),
            outputs: request,
            observable_weights: flag == Some(OBSERVABLE_WEIGHTS),
            input_weights: flag == Some(INPUT_WEIGHTS),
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
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    input_weights: bool,
    #[serde(flatten)]
    layout: Layout,
}

/// Initialization capability, and request flag, of evaluators needing every outer weight.
const INPUT_WEIGHTS: &str = "input_weights";
/// Request flag of the default transport, which weights only observable requests.
const OBSERVABLE_WEIGHTS: &str = "observable_weights";

/// Which `evaluate` requests append the points' outer weights after the coordinates.
///
/// The weights are inputs, for example to select a numerical precision. The worker
/// returns unweighted values and snapshots, and weights sparse observable contributions
/// once; the host applies the weights to everything else exactly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WeightTransport {
    /// Protocol default: observable requests only, flagged `observable_weights`.
    ObservableRequests,
    /// Negotiated `input_weights` capability: every request, flagged `input_weights`.
    EveryRequest,
}

impl WeightTransport {
    /// Read the optional capability; absent or `false` keeps the legacy requests.
    fn negotiate(initialized: &Value) -> Result<Self, EngineError> {
        match initialized.get(INPUT_WEIGHTS) {
            None | Some(Value::Bool(false)) => Ok(Self::ObservableRequests),
            Some(Value::Bool(true)) => Ok(Self::EveryRequest),
            Some(other) => Err(EngineError::build(format!(
                "evaluator capability '{INPUT_WEIGHTS}' must be a boolean, got {other}"
            ))),
        }
    }

    /// The flag announcing this request's weight block; at most one flag is ever sent.
    fn request_flag(self, request: &crate::EvaluationRequest) -> Option<&'static str> {
        match self {
            Self::EveryRequest => Some(INPUT_WEIGHTS),
            Self::ObservableRequests => request.observables.then_some(OBSERVABLE_WEIGHTS),
        }
    }
}

/// The coordinate layout and binary block of `batch`; when `weighted`, each
/// point's total weight follows the coordinates bit for bit.
///
/// # Errors
///
/// Rejects a non-finite total weight before anything is sent. Zero and signed
/// weights are valid.
fn encode_inputs(
    codec: &BatchCodec,
    batch: &Batch,
    weighted: bool,
) -> Result<(Layout, Vec<u8>), EngineError> {
    // The encoder walks the rows several times; multiply the weight
    // factors once, and only when the weights are sent.
    let totals = if weighted {
        batch
            .points()
            .iter()
            .map(|point| {
                let weight = point.total_weight();
                if weight.is_finite() {
                    Ok(weight)
                } else {
                    Err(EngineError::eval(format!(
                        "cannot send non-finite outer weight {weight} to a process evaluator"
                    )))
                }
            })
            .collect::<Result<Vec<f64>, _>>()?
    } else {
        Vec::new()
    };
    let rows = batch.points().iter().enumerate().map(|(index, point)| Row {
        discrete: &point.discrete,
        continuous: &point.continuous,
        weight: totals.get(index).copied().unwrap_or(1.0),
    });
    let weights = if weighted {
        Weights::Observable
    } else {
        Weights::Unit
    };
    Ok(codec.encode_rows(rows, weights))
}

struct ProcessRuntimeWorker {
    process: ProcessWorker,
    codec: BatchCodec,
    metadata: Value,
    descriptor: crate::EvaluatorDescriptor,
    decoder: crate::evaluation::wire::Decoder,
    weights: WeightTransport,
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
        let weights = WeightTransport::negotiate(&response)?;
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
            weights,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{ProcessEvaluator, ProcessEvaluatorParams, WeightTransport, encode_inputs};
    use crate::evaluation::{Evaluator, EvaluatorBatch};
    use crate::{
        AccumulatorConfig, AccumulatorState, Batch, EngineError, EvalBatchOptions,
        EvaluationRequest, Point, ProcessConfig,
    };
    use gammaboard_process::BatchCodec;
    use serde_json::json;
    use std::env;

    /// Binary64 edge cases, and a total weight formed by two factors (2.5 · 3).
    fn weighted_batch() -> Batch {
        let mut transformed = Point::new(vec![0.875], vec![], 2.5);
        transformed.add_weight_factor("transform_jacobian", 3.0);
        Batch::new(vec![
            Point::new(vec![0.125], vec![], 0.1 + 0.2),
            Point::new(vec![0.25], vec![], -0.0),
            Point::new(vec![0.375], vec![], f64::from_bits(1)),
            Point::new(vec![0.5], vec![], -1.25e-3),
            Point::new(vec![0.625], vec![], 0.0),
            transformed,
        ])
    }

    fn overflowing_point() -> Point {
        let mut point = Point::new(vec![0.5], vec![], f64::MAX);
        point.add_weight_factor("transform_jacobian", 2.0);
        point
    }

    /// The independent wire peer in `tests/fixtures/weight_probe_evaluator.py`.
    fn probe(mode: &str) -> Result<ProcessEvaluator, EngineError> {
        let python = env::var("GAMMABOARD_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
        ProcessEvaluator::from_params(ProcessEvaluatorParams {
            process: ProcessConfig {
                command: vec![
                    python,
                    "-u".into(),
                    concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/fixtures/weight_probe_evaluator.py"
                    )
                    .into(),
                    mode.into(),
                ],
                cwd: None,
                args: json!({}),
                shutdown_grace_seconds: 30,
            },
            domain: None,
            descriptor: None,
        })
    }

    #[test]
    fn input_weight_capability_is_optional_and_strictly_boolean() {
        for (initialized, expected) in [
            (
                json!({"ok": true}),
                Some(WeightTransport::ObservableRequests),
            ),
            (
                json!({"ok": true, "input_weights": false}),
                Some(WeightTransport::ObservableRequests),
            ),
            (
                json!({"ok": true, "input_weights": true}),
                Some(WeightTransport::EveryRequest),
            ),
            (json!({"ok": true, "input_weights": "true"}), None),
            (json!({"ok": true, "input_weights": 1}), None),
            (json!({"ok": true, "input_weights": null}), None),
        ] {
            assert_eq!(
                WeightTransport::negotiate(&initialized).ok(),
                expected,
                "{initialized}"
            );
        }
    }

    #[test]
    fn one_flag_announces_weights_and_legacy_value_requests_carry_none() {
        let values = EvaluationRequest::values(["value"]);
        let observables = EvaluationRequest {
            observables: true,
            ..values.clone()
        };
        // Legacy evaluators keep the exact v10 requests.
        assert_eq!(
            WeightTransport::ObservableRequests.request_flag(&values),
            None
        );
        assert_eq!(
            WeightTransport::ObservableRequests.request_flag(&observables),
            Some("observable_weights")
        );
        // The negotiated block replaces, never duplicates, the observable weights.
        for request in [&values, &observables] {
            assert_eq!(
                WeightTransport::EveryRequest.request_flag(request),
                Some("input_weights")
            );
        }
    }

    #[test]
    fn appended_weights_follow_the_coordinates_bit_for_bit() {
        let batch = weighted_batch();
        let codec = BatchCodec::new(crate::Domain::continuous(1)).unwrap();
        let (_, coordinates) = encode_inputs(&codec, &batch, false).unwrap();
        let (_, inputs) = encode_inputs(&codec, &batch, true).unwrap();
        let (head, weights) = inputs.split_at(coordinates.len());
        assert_eq!(head, coordinates);
        let expected: Vec<u8> = batch
            .points()
            .iter()
            .flat_map(|point| point.total_weight().to_le_bytes())
            .collect();
        assert_eq!(weights, expected);
        assert_eq!(&weights[..8], &0x3fd3_3333_3333_3334_u64.to_le_bytes());
        assert_eq!(&weights[8..16], &[0, 0, 0, 0, 0, 0, 0, 0x80], "signed zero");
        assert_eq!(&weights[16..24], &1_u64.to_le_bytes(), "subnormal");
        assert_eq!(&weights[40..], &7.5_f64.to_le_bytes(), "total weight");
        for point in [overflowing_point(), Point::new(vec![0.5], vec![], f64::NAN)] {
            let batch = Batch::new(vec![point]);
            assert!(encode_inputs(&codec, &batch, true).is_err());
            // Unweighted requests never read the weights.
            assert!(encode_inputs(&codec, &batch, false).is_ok());
        }
    }

    #[test]
    fn negotiated_input_weights_reach_value_requests_and_are_applied_once() {
        let mut evaluator = probe("input_weights").expect("probe evaluator");
        let batch = weighted_batch();
        // The probe returns the received weight beside its unweighted value.
        let rows = evaluator
            .eval_values(&batch, &["weight".into(), "value".into()])
            .expect("value request");
        assert_eq!(rows.len(), 2 * batch.len());
        for (row, point) in rows.as_chunks::<2>().0.iter().zip(batch.points()) {
            assert_eq!(row[0].to_bits(), point.total_weight().to_bits());
            assert_eq!(row[1], point.continuous[0]);
        }
        let result = evaluator
            .eval_batch(
                &batch,
                &AccumulatorConfig::FullVector {
                    components: vec!["value".into()],
                },
                EvalBatchOptions::default(),
            )
            .expect("host reduction");
        let AccumulatorState::FullVector(state) = result.accumulator else {
            panic!("full vector result");
        };
        let weighted_once: Vec<f64> = batch
            .points()
            .iter()
            .map(|point| point.continuous[0] * point.total_weight())
            .collect();
        assert_eq!(state.values_row_major, weighted_once);
        assert!(
            evaluator
                .eval_values(&Batch::new(vec![]), &["weight".into()])
                .expect("empty batch")
                .is_empty()
        );
        // A non-finite total weight is rejected before any frame is written.
        assert!(
            evaluator
                .eval_values(&Batch::new(vec![overflowing_point()]), &["value".into()])
                .is_err()
        );
        assert_eq!(
            evaluator
                .eval_values(&batch, &["weight".into(), "value".into()])
                .expect("request after a rejected batch"),
            rows
        );
    }

    #[test]
    fn legacy_evaluators_keep_coordinate_only_value_requests() {
        // The probe rejects any weight flag or block in an unflagged value request.
        let mut evaluator = probe("legacy").expect("probe evaluator");
        let batch = weighted_batch();
        assert_eq!(
            evaluator
                .eval_values(&batch, &["value".into()])
                .expect("legacy value request"),
            batch
                .points()
                .iter()
                .map(|point| point.continuous[0])
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn malformed_input_weight_capability_fails_initialization() {
        let Err(error) = probe("malformed") else {
            panic!("a non-boolean capability must not initialize");
        };
        assert!(error.to_string().contains("input_weights"), "{error}");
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
}
