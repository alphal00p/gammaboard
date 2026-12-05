//! The native unit evaluator behind a process boundary, using production codecs.
#[path = "../../process_api/examples/common/batch.rs"]
mod batch;
#[path = "../../process_api/examples/common/wire.rs"]
mod wire;

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use gammaboard::evaluation::{UnitEvaluatorParams, wire as evaluation_wire};
use gammaboard::{Domain, Evaluator, EvaluatorConfig};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Synthetic evaluator: native unit workload over the process API")]
struct Args {
    /// Print the descriptor and configuration for a unit evaluator argument JSON.
    #[arg(long, conflicts_with = "check")]
    describe: Option<PathBuf>,
    /// Compare native/process results and warmed callback+adapter time, without a database.
    #[arg(long)]
    check: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "binary")]
    format: Format,
    #[arg(long, default_value = "16", value_parser = clap::value_parser!(u32).range(1..))]
    samples: u32,
    #[arg(long, default_value = "5", value_parser = clap::value_parser!(u32).range(1..))]
    repetitions: u32,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Binary,
    Json,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Initialize {
    protocol: String,
    role: String,
    domain: Option<Domain>,
    #[serde(rename = "output")]
    _output: Option<Value>,
    args: UnitEvaluatorParams,
}

struct Worker {
    evaluator: Box<dyn Evaluator>,
    encoder: evaluation_wire::Encoder,
}

impl Worker {
    fn initialize(params: Initialize) -> Result<Self> {
        ensure!(
            params.protocol == "gammaboard-jsonrpc-v10",
            "unsupported protocol"
        );
        ensure!(params.role == "evaluator", "expected evaluator role");
        let evaluator = (EvaluatorConfig::Unit {
            params: params.args,
        })
        .build()?;
        ensure!(
            params
                .domain
                .is_none_or(|domain| domain == evaluator.domain()),
            "domain mismatch"
        );
        Ok(Self {
            evaluator,
            encoder: Default::default(),
        })
    }

    fn evaluate(
        &mut self,
        mut params: Value,
        binary: &[u8],
        format: Format,
    ) -> Result<(evaluation_wire::EvaluationResponse, Vec<u8>)> {
        let fields = params
            .as_object_mut()
            .context("expected evaluation parameters")?;
        let request: gammaboard::EvaluationRequest =
            serde_json::from_value(fields.remove("outputs").context("missing outputs")?)?;
        let encoding = fields.remove("encoding").context("missing encoding")?;
        let compact = encoding == evaluation_wire::ENCODING;
        ensure!(
            encoding == "json" || (compact && matches!(format, Format::Binary)),
            "unsupported encoding"
        );
        fields.insert("components".into(), json!(request.components));
        let params = serde_json::from_value::<batch::EvalBatch>(params)?;
        ensure!(
            params.components == request.components && params.observable_encoding.is_none(),
            "unexpected legacy output fields"
        );
        let batch = params.decode(binary, &self.evaluator.domain())?;
        let mut bytes = Vec::new();
        let mut samples = Vec::new();
        gammaboard::evaluate_requested(self.evaluator.as_mut(), &batch, &request, &mut |sample| {
            if compact {
                self.encoder.append(&sample, &request, &mut bytes)
            } else {
                samples.push(sample);
                Ok(())
            }
        })?;
        let response = if compact {
            self.encoder.response()?
        } else {
            evaluation_wire::EvaluationResponse {
                samples: Some(samples),
                ..Default::default()
            }
        };
        Ok((response, bytes))
    }
}

fn serve(format: Format) -> Result<()> {
    let mut input = std::io::stdin().lock();
    let mut output = std::io::BufWriter::new(std::io::stdout().lock());
    let mut worker: Option<Worker> = None;
    while let Some(request) = wire::read_request(&mut input).map_err(anyhow::Error::msg)? {
        let stop = request.method == "shutdown";
        let result = (|| -> Result<(Value, Vec<u8>)> {
            match request.method.as_str() {
                "initialize" => {
                    ensure!(
                        worker.is_none() && request.binary.is_empty(),
                        "invalid initialization"
                    );
                    let initialized = Worker::initialize(serde_json::from_value(request.params)?)?;
                    let result = json!({"ok":true, "evaluation_protocol":gammaboard::evaluation::contract::EVALUATION_PROTOCOL,
                        "evaluation_encodings":if matches!(format,Format::Binary) { vec![evaluation_wire::ENCODING,"json"] } else { vec!["json"] },
                        "descriptor":initialized.evaluator.descriptor(), "metadata":initialized.evaluator.metadata()});
                    worker = Some(initialized);
                    Ok((result, vec![]))
                }
                "evaluate" => {
                    let (result, bytes) = worker
                        .as_mut()
                        .context("worker not initialized")?
                        .evaluate(request.params, &request.binary, format)?;
                    Ok((serde_json::to_value(result)?, bytes))
                }
                "diagnostics" => Ok((
                    json!({"diagnostics":worker.as_mut().context("worker not initialized")?.evaluator.diagnostics()}),
                    vec![],
                )),
                "shutdown" => Ok((json!({"ok":true}), vec![])),
                _ => anyhow::bail!("unsupported method {}", request.method),
            }
        })();
        match result {
            Ok((result, bytes)) => wire::send_result(&mut output, request.id, result, &bytes),
            Err(error) => wire::send_error(&mut output, request.id, &format!("{error:#}")),
        }
        .map_err(anyhow::Error::msg)?;
        if stop {
            break;
        }
    }
    Ok(())
}

fn check(params: UnitEvaluatorParams, args: &Args) -> Result<Value> {
    use gammaboard::{AccumulatorConfig, Batch, EvalBatchOptions, EvaluatorBatch, Point};
    use std::time::Instant;
    let native = EvaluatorConfig::Unit {
        params: params.clone(),
    };
    let process: EvaluatorConfig = serde_json::from_value(json!({"kind":"process_evaluator",
        "command":[std::env::current_exe()?,"--format", if matches!(args.format,Format::Binary) {"binary"} else {"json"}],
        "args":params}))?;
    let batch = Batch::from_iter((0..args.samples).map(|i| {
        Point::new(
            vec![(i as f64 + 0.5) / args.samples as f64; params.continuous_dims],
            vec![0; params.discrete_dims],
            1.0,
        )
    }));
    let mut configs = vec![("values", AccumulatorConfig::scalar())];
    if params.observables.is_some() {
        configs.push(("observables", AccumulatorConfig::Gammaloop));
    }
    let mut measurements = Vec::new();
    for (channel, accumulator) in configs {
        let mut reference = None;
        for (path, config) in [("native", &native), ("process", &process)] {
            let mut evaluator = config.build()?;
            let options = EvalBatchOptions {
                require_training_values: true,
                stratification: None,
            };
            for _ in 0..3 {
                evaluator.eval_batch(&batch, &accumulator, options)?;
            }
            let mut seconds = Vec::new();
            for _ in 0..args.repetitions {
                let start = Instant::now();
                let result = evaluator.eval_batch(&batch, &accumulator, options)?;
                seconds.push(start.elapsed().as_secs_f64());
                let output = json!({"accumulator":result.accumulator.to_json()?, "feedback":result.feedback.as_ref().map(|f| f.values().into_owned())});
                if let Some(reference) = &reference {
                    ensure!(
                        &output == reference,
                        "native/process or repeated result mismatch"
                    );
                } else {
                    reference = Some(output);
                }
            }
            measurements.push(json!({"path":path,"channel":channel,"batch_seconds":seconds,"diagnostics":evaluator.diagnostics()}));
        }
    }
    Ok(
        json!({"samples_per_batch":args.samples,"repetitions":args.repetitions,"results_match":true,
        "scope":"Warmed evaluation plus host reduction; process includes adapters. No database, sampler, startup or result serialization.",
        "config":params,"measurements":measurements}),
    )
}

fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(path) = args.describe.as_ref().or(args.check.as_ref()) {
        let params: UnitEvaluatorParams = serde_json::from_slice(&std::fs::read(path)?)?;
        let result = if args.check.is_some() {
            check(params, &args)?
        } else {
            let evaluator = (EvaluatorConfig::Unit { params }).build()?;
            json!({"descriptor":evaluator.descriptor(),"metadata":evaluator.metadata()})
        };
        println!("{}", serde_json::to_string_pretty(&result)?);
        Ok(())
    } else {
        serve(args.format)
    }
}
