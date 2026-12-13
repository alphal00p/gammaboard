//! Each role driven through its request loop over in-memory frames.

use std::io::{self, BufRead, Write};

use gammaboard_process::batch::{extend_f64, read_f64, read_i64};
use gammaboard_process::{
    ensure, serve_batch_transform, serve_evaluator, serve_materializer, serve_sampler, wire, Batch,
    BatchTransform, Domain, DomainBranch, Error, EvaluationBatch, EvaluationRequest, Evaluator,
    EvaluatorDescriptor, Feedback, Generation, Materializer, Result, SampleBatch, SampleDetails,
    SampleDiagnostics, Sampler, SamplerInit, Subspace,
};
use serde_json::{json, Value};

type Call = (&'static str, Value, Vec<u8>);
type Reply = (Value, Vec<u8>);

/// Send every call in one session and return each response's result or error.
fn session(
    serve: impl FnOnce(&mut &[u8], &mut Vec<u8>) -> io::Result<()>,
    calls: Vec<Call>,
) -> Vec<std::result::Result<Reply, String>> {
    let mut input = Vec::new();
    for (id, (method, params, binary)) in calls.iter().enumerate() {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        wire::write_frame(&mut input, &serde_json::to_vec(&request).unwrap(), binary).unwrap();
    }
    let mut output = Vec::new();
    serve(&mut input.as_slice(), &mut output).unwrap();
    let mut output = output.as_slice();
    let replies: Vec<_> = (0..calls.len())
        .map(|id| {
            let (json, binary) = wire::read_frame(&mut output).unwrap().unwrap();
            let response: Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(response["jsonrpc"], "2.0");
            assert_eq!(response["id"], id);
            match response.get("error") {
                Some(error) => {
                    assert_eq!(error["code"], wire::ERROR_CODE);
                    Err(error["message"].as_str().unwrap().to_owned())
                }
                None => Ok((response["result"].clone(), binary)),
            }
        })
        .collect();
    assert!(wire::read_frame(&mut output).unwrap().is_none());
    replies
}

fn init(role: &str, domain: &Domain, extra: Value) -> Call {
    let mut params = json!({
        "protocol": wire::PROTOCOL, "role": role, "domain": domain, "args": {"scale": 2.0},
    });
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    ("initialize", params, vec![])
}

fn ragged() -> Domain {
    Domain::discrete(
        None,
        [
            DomainBranch::new(0, Domain::continuous(1)),
            DomainBranch::new(1, Domain::continuous(2)),
        ],
    )
}

struct Sum(f64);

impl Evaluator for Sum {
    fn new(domain: Option<&Domain>, args: Value) -> Result<Self> {
        ensure!(domain.is_none_or(|d| *d == ragged()), "unexpected domain");
        Ok(Self(args["scale"].as_f64().unwrap_or(1.0)))
    }

    fn descriptor(&self) -> EvaluatorDescriptor {
        EvaluatorDescriptor {
            details: true,
            diagnostics: true,
            ..EvaluatorDescriptor::values(ragged(), ["real", "imag"])
        }
    }

    fn evaluate(&mut self, batch: &Batch, request: &EvaluationRequest) -> Result<EvaluationBatch> {
        let mut result = EvaluationBatch::default();
        for row in batch.rows() {
            let real = self.0 * row.continuous.iter().sum::<f64>();
            ensure!(real < 100.0, "value out of range");
            for component in &request.components {
                result.values.push(match component.as_str() {
                    "real" => real,
                    _ => row.discrete[0] as f64,
                });
            }
        }
        result.details = Some(
            batch
                .rows()
                .map(|row| SampleDetails {
                    integrand_value_re: row.continuous[0],
                    integrand_value_im: 0.0,
                    parameterization_jacobian: None,
                })
                .collect(),
        );
        result.diagnostics = Some(vec![SampleDiagnostics::default(); batch.len()]);
        Ok(result)
    }

    fn metadata(&self) -> Value {
        json!({"scale": self.0})
    }
}

/// Two samples: `[0 | 0.25]` and `[1 | 0.5, 1.0]`.
fn ragged_points(first: f64) -> Vec<u8> {
    let mut binary: Vec<u8> = [0_i64, 1].into_iter().flat_map(i64::to_le_bytes).collect();
    extend_f64(&mut binary, &[first, 0.5, 1.0]);
    binary
}

fn evaluate(outputs: Value, binary: Vec<u8>) -> Call {
    (
        "evaluate",
        json!({"nr_samples": 2, "outputs": outputs, "xs_continuous_offsets": [0, 1, 3]}),
        binary,
    )
}

#[test]
fn evaluator_serves_selected_outputs() {
    let serve = |reader: &mut &[u8], writer: &mut Vec<u8>| serve_evaluator::<Sum>(reader, writer);
    let replies = session(
        serve,
        vec![
            ("evaluate", json!({}), vec![]),
            init("sampler", &ragged(), json!({})),
            init("evaluator", &Domain::continuous(1), json!({})),
            init("evaluator", &ragged(), json!({})),
            ("diagnostics", json!({}), vec![]),
            evaluate(json!({"components": ["imag", "real"]}), ragged_points(0.25)),
            evaluate(
                json!({"components": ["real"], "details": true, "diagnostics": true}),
                ragged_points(0.25),
            ),
            evaluate(json!({"components": ["real"]}), ragged_points(90.0)),
            evaluate(json!({"components": ["value"]}), ragged_points(0.25)),
            evaluate(
                json!({"components": ["real"], "observables": true}),
                ragged_points(0.25),
            ),
            evaluate(json!({"components": []}), ragged_points(0.25)),
            evaluate(
                json!({"components": ["real"]}),
                ragged_points(0.25)[8..].to_vec(),
            ),
            ("eval_batch", json!({}), vec![]),
            evaluate(json!({"components": ["real"]}), ragged_points(0.25)),
        ],
    );
    assert_eq!(replies[0].as_ref().unwrap_err(), "worker not initialized");
    assert!(replies[1]
        .as_ref()
        .unwrap_err()
        .contains("expected evaluator role"));
    assert!(
        replies[2].is_err(),
        "a mismatched configured domain must fail"
    );

    let (initialized, _) = replies[3].as_ref().unwrap();
    assert_eq!(initialized["ok"], true);
    assert_eq!(initialized["metadata"], json!({"scale": 2.0}));
    assert_eq!(
        initialized["evaluation_protocol"],
        "gammaboard-evaluation-v4"
    );
    assert!(initialized.get("evaluation_encodings").is_none());
    assert_eq!(initialized["descriptor"]["domain"], json!(ragged()));
    assert_eq!(initialized["descriptor"]["details"], true);
    assert_eq!(replies[4].as_ref().unwrap().0, json!({"diagnostics": {}}));

    let (response, binary) = replies[5].as_ref().unwrap();
    assert_eq!(response, &json!({}));
    assert_eq!(read_f64(binary), [0.0, 0.5, 1.0, 3.0]);

    let (response, binary) = replies[6].as_ref().unwrap();
    assert_eq!(response, &json!({}));
    // value, details (re, im, absent Jacobian), then 9 counters, 5 timings, 2 absent timings.
    let row = 8 + 17 + 9 * 8 + 5 * 8 + 2;
    assert_eq!(binary.len(), 2 * row);
    assert_eq!(read_f64(&binary[..8]), [0.5]);
    assert_eq!(read_f64(&binary[row..row + 16]), [3.0, 0.5]);
    assert_eq!(read_i64(&binary[25..33]), [1]);

    assert_eq!(replies[7].as_ref().unwrap_err(), "value out of range");
    for failed in &replies[8..13] {
        assert!(failed.is_err());
    }
    assert!(replies[12].as_ref().unwrap_err().contains("unknown method"));
    // Callback and protocol errors leave the worker usable.
    assert_eq!(read_f64(&replies[13].as_ref().unwrap().1), [0.5, 3.0]);
}

#[test]
fn evaluator_discovery_needs_no_domain_and_weights_need_observables() {
    let serve = |reader: &mut &[u8], writer: &mut Vec<u8>| serve_evaluator::<Sum>(reader, writer);
    let mut weighted = ragged_points(0.25);
    extend_f64(&mut weighted, &[1.0, -2.0]);
    let mut call = evaluate(json!({"components": ["real"]}), weighted);
    call.1["observable_weights"] = json!(true);
    let replies = session(
        serve,
        vec![
            (
                "initialize",
                json!({"protocol": wire::PROTOCOL, "role": "evaluator", "domain": null}),
                vec![],
            ),
            call,
            (
                "initialize",
                json!({"protocol": "gammaboard-jsonrpc-v9", "role": "evaluator"}),
                vec![],
            ),
            (
                "initialize",
                json!({"protocol": wire::PROTOCOL, "role": "evaluator", "args": [1]}),
                vec![],
            ),
        ],
    );
    assert_eq!(
        replies[0].as_ref().unwrap().0["metadata"],
        json!({"scale": 1.0})
    );
    assert_eq!(
        replies[1].as_ref().unwrap_err(),
        "unexpected observable weights"
    );
    assert!(replies[2]
        .as_ref()
        .unwrap_err()
        .contains("unsupported protocol"));
    assert_eq!(replies[3].as_ref().unwrap_err(), "args must be an object");
}

/// Opts in to input weights and returns each received weight as its value.
struct WeightEcho;

impl Evaluator for WeightEcho {
    const INPUT_WEIGHTS: bool = true;

    fn new(_domain: Option<&Domain>, _args: Value) -> Result<Self> {
        Ok(Self)
    }

    fn descriptor(&self) -> EvaluatorDescriptor {
        EvaluatorDescriptor::values(Domain::continuous(1), ["weight"])
    }

    fn evaluate(&mut self, batch: &Batch, _request: &EvaluationRequest) -> Result<EvaluationBatch> {
        Ok(EvaluationBatch {
            values: batch.weights().to_vec(),
            ..EvaluationBatch::default()
        })
    }
}

#[test]
fn input_weights_reach_every_request_of_opted_in_evaluators_only() {
    let weights = [0.1 + 0.2, -0.0];
    let mut weighted = Vec::new();
    extend_f64(&mut weighted, &[0.25, 0.5]);
    extend_f64(&mut weighted, &weights);
    let call = |flags: Value, binary: &[u8]| -> Call {
        let mut params = json!({"nr_samples": 2, "outputs": {"components": ["weight"]}});
        params
            .as_object_mut()
            .unwrap()
            .extend(flags.as_object().unwrap().clone());
        ("evaluate", params, binary.to_vec())
    };
    let serve =
        |reader: &mut &[u8], writer: &mut Vec<u8>| serve_evaluator::<WeightEcho>(reader, writer);
    let replies = session(
        serve,
        vec![
            init("evaluator", &Domain::continuous(1), json!({})),
            call(json!({"input_weights": true}), &weighted),
            call(json!({"input_weights": true}), &[]),
            call(json!({}), &weighted[..16]),
            call(json!({"observable_weights": true}), &weighted),
            call(
                json!({"input_weights": true, "observable_weights": true}),
                &weighted,
            ),
        ],
    );
    assert_eq!(replies[0].as_ref().unwrap().0["input_weights"], true);
    let (_, values) = replies[1].as_ref().unwrap();
    let values = read_f64(values);
    assert_eq!(values.len(), 2);
    for (value, weight) in values.iter().zip(weights) {
        assert_eq!(value.to_bits(), weight.to_bits(), "exact, signed weights");
    }
    assert!(
        replies[2].is_err(),
        "the weight block is checked against the sample count"
    );
    // Observable weights never stand in for the negotiated block.
    for failed in &replies[3..5] {
        assert!(failed
            .as_ref()
            .unwrap_err()
            .contains("missing input weights"));
    }
    assert_eq!(
        replies[5].as_ref().unwrap_err(),
        "unexpected observable weights"
    );

    // Evaluators that do not opt in keep the coordinate-only value requests.
    let serve = |reader: &mut &[u8], writer: &mut Vec<u8>| serve_evaluator::<Sum>(reader, writer);
    let mut weighted = ragged_points(0.25);
    extend_f64(&mut weighted, &[1.0, -2.0]);
    let mut flagged = evaluate(json!({"components": ["real"]}), weighted);
    flagged.1["input_weights"] = json!(true);
    let replies = session(
        serve,
        vec![init("evaluator", &ragged(), json!({})), flagged],
    );
    assert!(replies[0]
        .as_ref()
        .unwrap()
        .0
        .get("input_weights")
        .is_none());
    assert_eq!(replies[1].as_ref().unwrap_err(), "unexpected input weights");
}

/// Draws `x = k / 16` on one of two discrete branches and sums its feedback.
struct Counter {
    domain: Domain,
    drawn: usize,
    trained: f64,
    committed: Option<Value>,
}

impl Counter {
    fn state(init: SamplerInit, drawn: usize, trained: f64) -> Result<Self> {
        ensure!(init.args["scale"] == 2.0, "missing args");
        ensure!(
            init.evaluator_metadata == json!({"flavour": "b"}),
            "missing metadata"
        );
        Ok(Self {
            domain: init.domain,
            drawn,
            trained,
            committed: None,
        })
    }
}

impl Sampler for Counter {
    fn new(init: SamplerInit) -> Result<Self> {
        Self::state(init, 0, 0.0)
    }

    fn from_snapshot(snapshot: Value, init: SamplerInit) -> Result<Self> {
        let drawn = snapshot["drawn"]
            .as_u64()
            .ok_or_else(|| Error::msg("bad snapshot"))?;
        Self::state(
            init,
            drawn as usize,
            snapshot["trained"].as_f64().unwrap_or(0.0),
        )
    }

    fn from_stage(source_state: Value, source_args: Value, init: SamplerInit) -> Result<Self> {
        ensure!(
            source_args == json!({"source": true}),
            "missing source args"
        );
        Self::state(init, 0, source_state["trained"].as_f64().unwrap_or(0.0))
    }

    fn generate(&mut self, max_samples: usize) -> Result<Generation> {
        if self.drawn >= 4 {
            return Ok(Generation::Finished);
        }
        let mut batch = Batch::new();
        for _ in 0..max_samples.min(3) {
            batch.push(&[(self.drawn % 2) as i64], &[self.drawn as f64 / 16.0], 2.0);
            self.drawn += 1;
        }
        Ok(Generation::Batch(SampleBatch {
            training_remaining: Some(batch.len() + 5),
            batch,
        }))
    }

    fn feedback(&mut self, feedback: Feedback) -> Result<()> {
        self.trained += feedback.values().iter().sum::<f64>();
        Ok(())
    }

    fn snapshot(&mut self) -> Result<Value> {
        Ok(json!({"drawn": self.drawn, "trained": self.trained}))
    }

    fn checkpoint_committed(&mut self, snapshot: &Value) -> Result<()> {
        ensure!(
            snapshot != &json!({"reject": true}),
            "rejected notification"
        );
        self.committed = Some(snapshot.clone());
        Ok(())
    }

    fn pdf(&mut self, points: &Batch) -> Result<Option<Vec<Option<f64>>>> {
        Ok(Some(
            points
                .rows()
                .map(|row| (row.discrete[0] == 0).then_some(0.5))
                .collect(),
        ))
    }

    fn discrete_mass(&mut self, subspaces: &[Subspace]) -> Result<Option<Vec<Option<f64>>>> {
        Ok(Some(
            subspaces
                .iter()
                .map(|s| Some(0.5_f64.powi(s.fixed_dims.len() as i32)))
                .collect(),
        ))
    }

    fn diagnostics(&mut self) -> Value {
        json!({"domain": self.domain, "committed": self.committed})
    }

    fn persisted_output(&mut self) -> Value {
        json!({"trained": self.trained})
    }
}

fn sampler_session(
    initialization: Value,
    calls: Vec<Call>,
) -> Vec<std::result::Result<Reply, String>> {
    let domain = Domain::rectangular_with_cardinalities(1, [2]);
    let extra = json!({"evaluator_metadata": {"flavour": "b"}, "initialization": initialization});
    let mut all = vec![init("sampler", &domain, extra)];
    all.extend(calls);
    session(
        |reader: &mut &[u8], writer: &mut Vec<u8>| serve_sampler::<Counter>(reader, writer),
        all,
    )
}

#[test]
fn sampler_generates_trains_and_reports() {
    let mut feedback: Vec<u8> = Vec::new();
    extend_f64(&mut feedback, &[1.0, 10.0, 100.0]);
    feedback.extend(
        [0_u64, 1, 0, 0, 0, 0]
            .into_iter()
            .flat_map(u64::to_le_bytes),
    );
    let replies = sampler_session(
        json!({"kind": "fresh"}),
        vec![
            ("generate", json!({"max_samples": 8}), vec![]),
            (
                "feedback",
                json!({"nr_values": 3, "stratum_prefixes": [[0], [1]]}),
                feedback.clone(),
            ),
            (
                "feedback",
                json!({"nr_values": 2, "stratum_prefixes": null}),
                feedback[..16].to_vec(),
            ),
            ("snapshot", json!({}), vec![]),
            ("generate", json!({"max_samples": 1}), vec![]),
            ("generate", json!({"max_samples": 1}), vec![]),
            ("generate", json!({"max_samples": 0}), vec![]),
            (
                "feedback",
                json!({"nr_values": 3, "stratum_prefixes": null}),
                feedback,
            ),
            (
                "checkpoint_committed",
                json!({"snapshot": {"drawn": 3}}),
                vec![],
            ),
            (
                "checkpoint_committed",
                json!({"snapshot": {"reject": true}}),
                vec![],
            ),
            ("checkpoint_committed", json!({"snapshot": null}), vec![]),
            ("diagnostics", json!({}), vec![]),
            ("persisted_output", json!({}), vec![]),
            (
                "pdf",
                json!({"nr_samples": 2, "xs_discrete_row_major": [0, 1],
                       "xs_continuous_row_major": [0.1, 0.2]}),
                vec![],
            ),
            (
                "discrete_mass",
                json!({"subspaces": [{"fixed_dims": []}, {"fixed_dims": [{"dim": 0, "value": 1}]}]}),
                vec![],
            ),
        ],
    );
    assert_eq!(
        replies[0].as_ref().unwrap().0,
        json!({"ok": true, "checkpoint_committed": true})
    );
    let (draw, binary) = replies[1].as_ref().unwrap();
    assert_eq!(
        draw,
        &json!({"kind": "batch", "nr_samples": 3, "training_remaining": 8})
    );
    assert_eq!(read_i64(&binary[..24]), [0, 1, 0]);
    assert_eq!(read_f64(&binary[24..]), [0.0, 0.0625, 0.125, 2.0, 2.0, 2.0]);

    assert_eq!(replies[2].as_ref().unwrap().0, json!({"ok": true}));
    replies[3].as_ref().unwrap();
    // The second value missed its stratum and is masked: 1 + 100, then 1 + 10.
    assert_eq!(
        replies[4].as_ref().unwrap().0,
        json!({"snapshot": {"drawn": 3, "trained": 112.0}})
    );
    assert_eq!(replies[5].as_ref().unwrap().0["nr_samples"], 1);
    assert_eq!(replies[6].as_ref().unwrap().0, json!({"kind": "finished"}));
    assert!(replies[7]
        .as_ref()
        .unwrap_err()
        .contains("positive integer"));
    assert_eq!(replies[8].as_ref().unwrap_err(), "invalid feedback length");
    replies[9].as_ref().unwrap();
    assert_eq!(replies[10].as_ref().unwrap_err(), "rejected notification");
    assert!(replies[11].is_err());
    assert_eq!(
        replies[12].as_ref().unwrap().0["diagnostics"]["committed"],
        json!({"drawn": 3})
    );
    assert_eq!(
        replies[13].as_ref().unwrap().0,
        json!({"output": {"trained": 112.0}})
    );
    assert_eq!(
        replies[14].as_ref().unwrap().0,
        json!({"values": [0.5, null]})
    );
    assert_eq!(
        replies[15].as_ref().unwrap().0,
        json!({"values": [1.0, 0.5]})
    );
}

#[test]
fn sampler_restores_hands_off_and_rejects_untagged_initialization() {
    let snapshot = |initialization| {
        let replies = sampler_session(initialization, vec![("snapshot", json!({}), vec![])]);
        replies[0].as_ref().map_err(Clone::clone)?;
        Ok::<_, String>(replies[1].as_ref().unwrap().0["snapshot"].clone())
    };
    let state = json!({"drawn": 3, "trained": 7.5});
    assert_eq!(
        snapshot(json!({"kind": "restore", "state": state})).unwrap(),
        state
    );
    assert_eq!(
        snapshot(json!({"kind": "from_stage", "source_state": state,
                        "source_args": {"source": true}}))
        .unwrap(),
        json!({"drawn": 0, "trained": 7.5})
    );
    for bad in [
        json!(null),
        json!({"kind": "restore", "state": null}),
        json!({"kind": "restore"}),
        json!({"kind": "fresh", "state": state}),
        json!({"kind": "from_stage", "source_state": null, "source_args": {}}),
        json!({"kind": "from_stage", "source_state": state, "source_args": []}),
        json!({"kind": "resume"}),
    ] {
        assert!(snapshot(bad.clone()).is_err(), "{bad} must be rejected");
    }
}

struct Halve;

impl Materializer for Halve {
    fn new(_domain: &Domain, _args: Value) -> Result<Self> {
        Ok(Self)
    }

    fn materialize_batch(&mut self, latent_batch: &Value) -> Result<Batch> {
        let mut batch = Batch::new();
        for value in latent_batch["payload"]["values"]
            .as_array()
            .into_iter()
            .flatten()
        {
            batch.push(&[], &[value.as_f64().unwrap_or(f64::NAN) / 2.0], 1.0);
        }
        Ok(batch)
    }
}

impl BatchTransform for Halve {
    fn new(_domain: &Domain, _args: Value) -> Result<Self> {
        Ok(Self)
    }

    fn transform_batch(&mut self, batch: &Batch) -> Result<Batch> {
        let mut result = Batch::new();
        for row in batch.rows().filter(|row| row.continuous[0] < 0.9) {
            result.push(row.discrete, &[row.continuous[0] / 2.0], 2.0 * row.weight);
        }
        Ok(result)
    }
}

#[test]
fn materializer_and_transform_exchange_json_batches() {
    let domain = Domain::continuous(1);
    let latent = |values: Value| {
        (
            "materialize_batch",
            json!({"nr_samples": 2, "latent_batch": {"nr_samples": 2, "payload": {"values": values}}}),
            vec![],
        )
    };
    let replies = session(
        |reader: &mut &[u8], writer: &mut Vec<u8>| serve_materializer::<Halve>(reader, writer),
        vec![
            init("materializer", &domain, json!({})),
            latent(json!([0.5, 1.0])),
            latent(json!([0.5])),
            latent(json!([0.5, "x"])),
            ("transform_batch", json!({}), vec![]),
        ],
    );
    assert_eq!(replies[0].as_ref().unwrap().0, json!({"ok": true}));
    assert_eq!(
        replies[1].as_ref().unwrap().0,
        json!({"xs_discrete_row_major": [], "xs_continuous_row_major": [0.25, 0.5],
               "weights": [1.0, 1.0]})
    );
    assert_eq!(
        replies[2].as_ref().unwrap_err(),
        "batch sample count mismatch"
    );
    assert!(replies[3].is_err() && replies[4].is_err());

    let transform = |xs: Value, weights: Value| {
        (
            "transform_batch",
            json!({"nr_samples": 2, "xs_discrete_row_major": [], "xs_continuous_row_major": xs,
                   "weights": weights}),
            vec![],
        )
    };
    let replies = session(
        |reader: &mut &[u8], writer: &mut Vec<u8>| serve_batch_transform::<Halve>(reader, writer),
        vec![
            init("batch_transform", &domain, json!({})),
            transform(json!([0.5, 0.25]), json!([1.0, 3.0])),
            transform(json!([0.5, 0.95]), json!([1.0, 3.0])),
            transform(json!([0.5, 0.25]), json!([1.0, 0.0])),
            transform(json!([0.5]), json!([1.0, 3.0])),
        ],
    );
    assert_eq!(
        replies[1].as_ref().unwrap().0,
        json!({"xs_discrete_row_major": [], "xs_continuous_row_major": [0.25, 0.125],
               "weights": [2.0, 6.0]})
    );
    assert_eq!(
        replies[2].as_ref().unwrap_err(),
        "batch sample count mismatch"
    );
    assert!(replies[3].is_err() && replies[4].is_err());
}

/// The loops accept any reader and writer, not only byte slices and vectors.
#[allow(dead_code)]
fn streams_are_generic(reader: &mut dyn BufRead, writer: &mut dyn Write) -> io::Result<()> {
    serve_evaluator::<Sum>(
        &mut io::BufReader::new(reader),
        &mut io::BufWriter::new(writer),
    )
}
