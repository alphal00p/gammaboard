//! Warmed native versus process evaluator calls, with result parity checks.
use anyhow::{Result, ensure};
use clap::Parser;
use gammaboard::evaluation::GammaLoopParams;
use gammaboard::{
    AccumulatorConfig, Batch, Domain, EvalBatchOptions, EvaluatorBatch, EvaluatorConfig, Point,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, hint::black_box, path::PathBuf, time::Instant};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    args: PathBuf,
    #[arg(long)]
    worker: PathBuf,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, value_delimiter = ',', default_value = "128,512,1024")]
    batch_sizes: Vec<usize>,
    #[arg(long, default_value_t = 8192)]
    samples: usize,
}

fn halton(mut index: usize, base: usize) -> f64 {
    let (mut value, mut scale) = (0., 1.);
    while index > 0 {
        scale /= base as f64;
        value += scale * (index % base) as f64;
        index /= base;
    }
    value
}

fn production_calls(
    config: &EvaluatorConfig,
    batch: &Batch,
    accumulator: &AccumulatorConfig,
    calls: usize,
) -> Result<Value> {
    let start = Instant::now();
    let mut evaluator = config.build()?;
    let initialization_seconds = start.elapsed().as_secs_f64();
    // Warm-up is excluded. Capture a numerical result for native/process parity.
    let mut reference_state = evaluator
        .eval_batch(batch, accumulator, EvalBatchOptions::default())?
        .accumulator;
    if let gammaboard::AccumulatorState::Gammaloop(g) = &mut reference_state {
        g.materialize_observables()?;
    }
    let reference = serde_json::to_value(reference_state)?;
    let mut durations = Vec::new();
    for _ in 0..calls {
        let start = Instant::now();
        drop(black_box(evaluator.eval_batch(
            batch,
            accumulator,
            EvalBatchOptions::default(),
        )?));
        durations.push(start.elapsed().as_secs_f64());
    }
    Ok(
        json!({"initialization_seconds":initialization_seconds,"seconds":durations,"reference":reference}),
    )
}

fn run(args: Args) -> Result<()> {
    ensure!(
        args.samples > 0 && args.batch_sizes.iter().all(|n| *n > 0 && *n <= 1024),
        "invalid batch sizes or sample budget"
    );
    let params: GammaLoopParams = serde_json::from_slice(&std::fs::read(&args.args)?)?;
    let native_config = EvaluatorConfig::Gammaloop {
        params: params.clone(),
    };
    let domain = native_config.build()?.domain();
    ensure!(
        domain == Domain::continuous(3),
        "this diagnostic uses the 3D gg→HHH state"
    );
    let mut rows = Vec::new();
    for size in args.batch_sizes {
        let calls = args.samples.div_ceil(size);
        let batch = Batch::from_iter(
            (1..=size)
                .map(|i| Point::new([2, 3, 5].map(|base| halton(i, base)).to_vec(), vec![], 1.)),
        );
        let process = || -> Result<EvaluatorConfig> {
            Ok(serde_json::from_value(json!({
                "kind":"process_evaluator", "command":[args.worker], "cwd":args.worker.parent(),
                "domain":domain,"args":params,
            }))?)
        };
        let vector = AccumulatorConfig::vector(
            vec!["real".into(), "imag".into()],
            gammaboard::TrainingProjection::Norm,
        );
        let mut measurements = BTreeMap::new();
        for (name, config, accumulator) in [
            (
                "native_observables",
                native_config.clone(),
                AccumulatorConfig::Gammaloop,
            ),
            (
                "process_observables",
                process()?,
                AccumulatorConfig::Gammaloop,
            ),
            ("native_values", native_config.clone(), vector.clone()),
            ("process_values", process()?, vector),
        ] {
            eprintln!("batch={size}, calls={calls}, measuring {name}");
            measurements.insert(
                name,
                production_calls(&config, &batch, &accumulator, calls)?,
            );
        }
        let a = &measurements["native_observables"]["reference"];
        let b = &measurements["process_observables"]["reference"];
        ensure!(
            a["bundle"] == b["bundle"],
            "native/process histogram mismatch"
        );
        let native_components = measurements["native_values"]["reference"]["components"]
            .as_array()
            .unwrap();
        let process_components = measurements["process_values"]["reference"]["components"]
            .as_array()
            .unwrap();
        ensure!(
            native_components.len() == 2 && process_components.len() == 2,
            "missing vector components"
        );
        for (a, b) in native_components.iter().zip(process_components) {
            for field in [
                "count",
                "sum_weighted_value",
                "sum_abs",
                "sum_sq",
                "sum_cu",
                "sum_four",
            ] {
                ensure!(
                    a["state"][field] == b["state"][field],
                    "native/process vector moment mismatch: {field}"
                );
            }
        }
        rows.push(
            json!({"batch_size":size,"calls":calls,"samples":calls*size,"production":measurements}),
        );
        std::fs::write(
            &args.output,
            serde_json::to_vec_pretty(&json!({"rows":rows}))?,
        )?;
    }
    Ok(())
}

fn main() -> Result<()> {
    run(Args::parse())
}
