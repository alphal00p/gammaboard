//! Capture a fixed reference stream; optionally use an untrained uniform proposal.
use anyhow::{Result, bail, ensure};
use clap::Parser;
use gammaboard::core::TrainingProjection;
use gammaboard::evaluation::EvaluatorBatch;
use gammaboard::sampling::Generation;
use gammaboard::{AccumulatorConfig, EvalBatchOptions, EvaluatorConfig, SamplingConfig};
use serde_json::json;
use std::path::PathBuf;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    evaluator: PathBuf,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, default_value_t = 40000)]
    samples: usize,
    #[arg(long, default_value_t = 5000)]
    window: usize,
    /// Do not adapt the sampling proposal while preparing the reference fixture.
    #[arg(long)]
    uniform: bool,
    #[arg(long, value_delimiter = ',', default_value = "real,imag")]
    components: Vec<String>,
}
fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        args.samples > 0 && args.window > 0 && !args.components.is_empty() && !args.output.exists(),
        "positive budgets and a new output file required"
    );
    let config: EvaluatorConfig = serde_json::from_slice(&std::fs::read(&args.evaluator)?)?;
    let mut evaluator = config.build()?;
    let domain = evaluator.domain();
    let sampling: SamplingConfig = serde_json::from_value(if args.uniform {
        json!({"kind":"naive_monte_carlo","seed":1234})
    } else {
        json!({"kind":"havana_training","seed":1234,"bins":64,"samples_for_update":args.window,"initial_training_rate":0.5,"final_training_rate":0.1})
    })?;
    let mut sampler = sampling.create(domain.clone(), Some(args.samples), evaluator.metadata())?;
    let mut materializer = sampling.build_materializer(&domain, None)?;
    let accumulator = AccumulatorConfig::vector(
        args.components.clone(),
        TrainingProjection::component(&args.components[0]),
    );
    let mut points = Vec::with_capacity(args.samples);
    let mut sum = 0.0;
    while points.len() < args.samples {
        let Generation::Batch { batch, .. } =
            sampler.generate(args.window.min(args.samples - points.len()))?
        else {
            bail!("unexpected generation status");
        };
        let concrete = materializer.materialize_batch(&batch)?;
        let result = evaluator.eval_batch(
            &concrete,
            &accumulator,
            EvalBatchOptions {
                require_training_values: true,
                stratification: None,
            },
        )?;
        let feedback = result.feedback.as_ref().expect("requested feedback");
        sum += feedback.values().iter().sum::<f64>();
        if !args.uniform {
            sampler.feedback(feedback)?;
        }
        points.extend(concrete.points().iter().map(|p| json!({"continuous":p.continuous,"discrete":p.discrete,"sampler_weight":p.total_weight()})));
        eprintln!("captured {}/{}", points.len(), args.samples);
    }
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&args.output)?;
    serde_json::to_writer(
        std::io::BufWriter::new(file),
        &json!({"domain":domain,"evaluator":config,"sampler":sampling,"stratification":null,"samples":points,"training_projection_sum":sum}),
    )?;
    Ok(())
}
