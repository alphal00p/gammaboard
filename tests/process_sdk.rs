//! The host's process adapters against workers built on the Rust SDK.
//!
//! This binary is its own worker: started with `GAMMABOARD_SDK_WORKER` set, it
//! serves that role over stdin/stdout instead of running the checks.
use gammaboard::core::{
    AccumulatorConfig, BatchTransformConfig, EvaluatorConfig, SamplingConfig, TrainingProjection,
};
use gammaboard::evaluation::EvaluatorBatch;
use gammaboard::{Batch, Domain, EvalBatchOptions, Point};
use gammaboard_process as sdk;
use serde_json::{Value, json};
use std::error::Error;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

const WORKER: &str = "GAMMABOARD_SDK_WORKER";

fn domain() -> Domain {
    Domain::rectangular_with_cardinalities(2, [3])
}

/// `scale * (x0 + x1 + d0)`, counting evaluated samples.
struct Shifted {
    scale: f64,
    count: usize,
}

impl sdk::Evaluator for Shifted {
    fn new(expected: Option<&Domain>, args: Value) -> sdk::Result<Self> {
        sdk::ensure!(expected.is_none_or(|d| *d == domain()), "unexpected domain");
        Ok(Self {
            scale: args["scale"].as_f64().unwrap_or(1.0),
            count: 0,
        })
    }

    fn descriptor(&self) -> sdk::EvaluatorDescriptor {
        sdk::EvaluatorDescriptor::values(domain(), ["value"])
    }

    fn evaluate(
        &mut self,
        batch: &sdk::Batch,
        _request: &sdk::EvaluationRequest,
    ) -> sdk::Result<sdk::EvaluationBatch> {
        self.count += batch.len();
        Ok(sdk::EvaluationBatch::values(
            batch
                .rows()
                .map(|row| {
                    self.scale * (row.continuous.iter().sum::<f64>() + row.discrete[0] as f64)
                })
                .collect(),
        ))
    }

    fn metadata(&self) -> Value {
        json!({"dims": 2})
    }

    fn diagnostics(&mut self) -> Value {
        json!({"count": self.count})
    }
}

/// Fixed points with weight two; feedback is summed into the snapshot.
struct Midpoints {
    metadata: Value,
    count: usize,
    total: f64,
}

impl sdk::Sampler for Midpoints {
    fn new(init: sdk::SamplerInit) -> sdk::Result<Self> {
        sdk::ensure!(init.domain == domain(), "unexpected domain");
        Ok(Self {
            metadata: init.evaluator_metadata,
            count: 0,
            total: 0.0,
        })
    }

    fn from_snapshot(snapshot: Value, init: sdk::SamplerInit) -> sdk::Result<Self> {
        let mut sampler = Self::new(init)?;
        sampler.count = serde_json::from_value(snapshot["count"].clone())?;
        sampler.total = serde_json::from_value(snapshot["total"].clone())?;
        Ok(sampler)
    }

    fn generate(&mut self, max_samples: usize) -> sdk::Result<sdk::Generation> {
        let mut batch = sdk::Batch::with_capacity(max_samples);
        for index in 0..max_samples {
            batch.push(&[(index % 3) as i64], &[0.5, 0.25], 2.0);
        }
        Ok(sdk::Generation::Batch(sdk::SampleBatch {
            batch,
            training_remaining: Some(1 << 20),
        }))
    }

    fn feedback(&mut self, feedback: sdk::Feedback) -> sdk::Result<()> {
        self.count += feedback.len();
        self.total += feedback.values().iter().sum::<f64>();
        Ok(())
    }

    fn snapshot(&mut self) -> sdk::Result<Value> {
        Ok(json!({"count": self.count, "total": self.total, "evaluator_metadata": self.metadata}))
    }

    fn diagnostics(&mut self) -> Value {
        json!({"count": self.count})
    }

    fn persisted_output(&mut self) -> Value {
        json!({"total": self.total})
    }
}

/// Doubles continuous coordinates and triples the weight.
struct Stretch;

impl sdk::BatchTransform for Stretch {
    fn new(_domain: &Domain, _args: Value) -> sdk::Result<Self> {
        Ok(Self)
    }

    fn transform_batch(&mut self, batch: &sdk::Batch) -> sdk::Result<sdk::Batch> {
        let mut out = sdk::Batch::with_capacity(batch.len());
        for row in batch.rows() {
            let stretched: Vec<_> = row.continuous.iter().map(|x| 2.0 * x).collect();
            out.push(row.discrete, &stretched, 3.0 * row.weight);
        }
        Ok(out)
    }
}

fn worker(kind: &str, role: &str) -> Result<Value> {
    Ok(json!({
        "kind": kind,
        "command": ["env", format!("{WORKER}={role}"), std::env::current_exe()?],
        "args": {"scale": 2.0},
    }))
}

fn options(require_training_values: bool) -> EvalBatchOptions<'static> {
    EvalBatchOptions {
        require_training_values,
        stratification: None,
    }
}

fn evaluator_and_sampler_roundtrip() -> Result {
    let accumulator =
        AccumulatorConfig::vector(vec!["value".into()], TrainingProjection::component("value"));
    let mut definition = worker("process_evaluator", "evaluator")?;
    definition["domain"] = json!(domain());
    let evaluator: EvaluatorConfig = serde_json::from_value(definition)?;
    let sampling: SamplingConfig = serde_json::from_value(worker("process_sampler", "sampler")?)?;
    let mut evaluator = evaluator.build()?;
    let metadata = evaluator.metadata();
    assert_eq!(metadata, json!({"dims": 2}));
    let mut sampler = sampling.create(domain(), None, metadata.clone())?;
    assert_eq!(sampler.snapshot()?["evaluator_metadata"], metadata);

    let (mut count, mut total) = (0, 0.0);
    for size in [1, 17, 4096] {
        let batch = sampler.generate(size)?.into_batch()?.payload.into_batch()?;
        assert_eq!(batch.len(), size);
        for (index, point) in batch.points().iter().enumerate() {
            assert_eq!(point.continuous, [0.5, 0.25]);
            assert_eq!(point.discrete, [(index % 3) as i64]);
            assert_eq!(point.total_weight(), 2.0);
        }
        let feedback = evaluator
            .eval_batch(&batch, &accumulator, options(true))?
            .feedback
            .expect("training feedback");
        let expected: Vec<_> = (0..size)
            .map(|index| 2.0 * (0.75 + (index % 3) as f64) * 2.0)
            .collect();
        assert_eq!(feedback.values().as_ref(), expected);
        // The JSON-free full-vector path decodes the same binary response.
        let collected = evaluator.eval_batch(
            &batch,
            &AccumulatorConfig::FullVector {
                components: vec!["value".into()],
            },
            options(false),
        )?;
        let gammaboard::AccumulatorState::FullVector(collected) = collected.accumulator else {
            panic!("full vector result");
        };
        assert_eq!(collected.values_row_major, expected);
        sampler.feedback(&feedback)?;
        count += size;
        total += expected.iter().sum::<f64>();
        assert_eq!(sampler.diagnostics(), json!({"count": count}));
        assert_eq!(sampler.persisted_output()?, Some(json!({"total": total})));
        assert_eq!(evaluator.diagnostics(), json!({"count": 2 * count}));
    }

    let bad = Batch::new(vec![Point::new(vec![f64::NAN, 0.0], vec![0], 1.0)]);
    assert!(
        evaluator
            .eval_batch(&bad, &accumulator, options(false))
            .is_err()
    );
    let good = Batch::new(vec![Point::new(vec![0.5, 0.5], vec![1], 1.0)]);
    assert!(
        evaluator
            .eval_batch(&good, &accumulator, options(false))
            .is_ok(),
        "worker survives a rejected request"
    );

    let snapshot = sampler.snapshot()?;
    assert_eq!(snapshot["count"], count);
    sampler.checkpoint_committed(&snapshot)?;
    Ok(())
}

fn batch_transform_roundtrip() -> Result {
    let config: BatchTransformConfig =
        serde_json::from_value(worker("process_batch_transform", "batch_transform")?)?;
    let mut transform = config.build(&domain())?;
    let transformed = transform.apply(Batch::new(vec![
        Point::new(vec![0.25, 0.5], vec![0], 1.0),
        Point::new(vec![0.75, 1.0], vec![2], 2.0),
    ]))?;
    assert_eq!(transformed.points()[0].continuous, [0.5, 1.0]);
    assert_eq!(transformed.points()[1].continuous, [1.5, 2.0]);
    assert_eq!(transformed.points()[1].discrete, [2]);
    assert_eq!(transformed.weights(), [3.0, 6.0]);
    Ok(())
}

fn main() -> Result {
    match std::env::var(WORKER).as_deref() {
        Ok("evaluator") => sdk::run_evaluator::<Shifted>(),
        Ok("sampler") => sdk::run_sampler::<Midpoints>(),
        Ok("batch_transform") => sdk::run_batch_transform::<Stretch>(),
        Ok(other) => return Err(format!("unknown worker role {other}").into()),
        Err(_) => {
            evaluator_and_sampler_roundtrip()?;
            batch_transform_roundtrip()?;
            println!("process_sdk: host adapters and SDK workers agree");
        }
    }
    Ok(())
}
