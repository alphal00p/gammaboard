//! Batch-boundary measurements; uses the production queue codec without changing it.
use crate::evaluation::accumulator_payload::{AccumulatorPayload, QueueEncoder, load_schema};
use crate::{
    AccumulatorConfig, AccumulatorState, Batch, EvalBatchOptions, EvaluatorBatch, EvaluatorConfig,
    Point,
};
use anyhow::{Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Instant};
#[path = "adapter.rs"]
mod adapter;
use adapter::persistent;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    fixture: Option<PathBuf>,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, default_value_t = 1024)]
    batch: usize,
    #[arg(long, default_value_t = 3)]
    calls: usize,
    #[arg(long)]
    full: bool,
    #[arg(long)]
    metadata: bool,
    #[arg(long)]
    database: Option<String>,
    #[arg(long)]
    publish: bool,
}
fn duration<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let start = Instant::now();
    let value = f();
    (value, start.elapsed().as_secs_f64())
}
pub fn main() -> Result<()> {
    let a = Args::parse();
    ensure!(a.batch > 0 && a.calls > 0, "positive budgets required");
    if let Some(database) = a.database {
        ensure!(
            database.contains("127.0.0.1") && database.contains("dashboard_bench_"),
            "private benchmark database required"
        );
        let config = serde_json::from_slice(&std::fs::read(&a.config)?)?;
        let result = tokio::runtime::Runtime::new()?.block_on(async {
            if a.publish {
                publish(&database, config).await
            } else {
                crate::benchmark::io::measure(&database, serde_json::from_value(config)?).await
            }
        })?;
        std::fs::write(a.output, serde_json::to_vec_pretty(&result)?)?;
        return Ok(());
    }
    let config: EvaluatorConfig = serde_json::from_slice(&std::fs::read(&a.config)?)?;
    if a.metadata {
        let (descriptor, seconds) = duration(|| config.resolve_descriptor());
        let descriptor = descriptor?;
        let (warm, warm_seconds) = duration(|| config.resolve_descriptor());
        warm?;
        std::fs::write(
            a.output,
            serde_json::to_vec_pretty(
                &json!({"seconds":seconds,"warm_seconds":warm_seconds,"descriptor":descriptor}),
            )?,
        )?;
        return Ok(());
    }
    let fixture: Value = serde_json::from_slice(&std::fs::read(a.fixture.expect("fixture"))?)?;
    let points = fixture["samples"].as_array().expect("samples");
    let batch = Batch::from_iter((0..a.batch).map(|i| {
        let p = &points[i % points.len()];
        Point::new(
            serde_json::from_value(p["continuous"].clone()).unwrap(),
            serde_json::from_value(p["discrete"].clone()).unwrap(),
            p["sampler_weight"].as_f64().unwrap(),
        )
    }));
    let accumulator: AccumulatorConfig = serde_json::from_value(if a.full {
        json!("gammaloop")
    } else {
        json!({"kind":"vector","components":["real","imag"],"training_projection":{"kind":"norm"},"moments":4})
    })?;
    let (built, initialization_seconds) = duration(|| config.build());
    let mut evaluator = built?;
    let (first, first_seconds) =
        duration(|| evaluator.eval_batch(&batch, &accumulator, EvalBatchOptions::default()));
    let first = first?;
    ensure!(
        first.accumulator.sample_count() == a.batch as i64,
        "incorrect sample count"
    );
    let reference = persistent(&first.accumulator)?;
    // Separate requests hold details/diagnostics off, isolating observable production.
    let mut selected = Vec::new();
    for obs in [false, true] {
        let request = crate::EvaluationRequest {
            components: vec!["real".into(), "imag".into()],
            observables: obs,
            details: false,
            diagnostics: false,
        };
        let (checked, seconds) = duration(|| {
            evaluator.evaluate(&batch, &request, &mut |s| {
                std::hint::black_box(s);
                Ok(())
            })
        });
        checked?;
        selected.push(json!({"observables":obs,"seconds":seconds}));
    }
    let mut seconds = Vec::new();
    for _ in 0..a.calls {
        let (result, time) =
            duration(|| evaluator.eval_batch(&batch, &accumulator, EvalBatchOptions::default()));
        ensure!(
            result?.accumulator.sample_count() == a.batch as i64,
            "incorrect sample count"
        );
        seconds.push(time);
    }
    let mut encoder = QueueEncoder::default();
    let (encoded, first_encode_seconds) = duration(|| encoder.encode(&first.accumulator));
    let encoded = encoded?;
    let schema = encoded
        .schema
        .as_ref()
        .map(|s| load_schema(&s.id, &s.bytes).map(Arc::new))
        .transpose()?;
    let schema_bytes = encoded.schema.as_ref().map_or(0, |s| s.bytes.len());
    let decode = || {
        let mut p = AccumulatorPayload::compact(
            encoded.bytes.clone(),
            encoded.schema.as_ref().map(|s| s.id.clone()),
        );
        if let Some(s) = &schema {
            p.attach_schema(s.clone());
        }
        p.decode()
    };
    let mut codecs = Vec::new();
    let mut merged = AccumulatorState::from_config(&accumulator);
    for _ in 0..a.calls.max(6) {
        let (_, encode_seconds) = duration(|| encoder.encode(&first.accumulator).unwrap());
        let (decoded, decode_seconds) = duration(decode);
        let decoded = decoded?;
        let (done, merge_seconds) = duration(|| merged.merge(decoded));
        done?;
        codecs.push(json!({"encode_seconds":encode_seconds,"decode_seconds":decode_seconds,"merge_seconds":merge_seconds}));
    }
    let (snapshot, snapshot_seconds) = duration(|| persistent(&merged));
    let snapshot = snapshot?;
    let (snapshot_bytes, serialize_seconds) = duration(|| serde_json::to_vec(&snapshot).unwrap());
    let prepared = a.output.with_extension("prepared.json");
    std::fs::write(&prepared, serde_json::to_vec(&first)?)?;
    std::fs::write(a.output.with_extension("queue.bin"), &encoded.bytes)?;
    if let Some(schema) = &encoded.schema {
        std::fs::write(a.output.with_extension("schema.bin"), &schema.bytes)?;
    }
    std::fs::write(
        &a.output,
        serde_json::to_vec_pretty(
            &json!({"batch":a.batch,"calls":a.calls,"full":a.full,"initialization_seconds":initialization_seconds,"first_seconds":first_seconds,"seconds":seconds,"selected_outputs":selected,"first_encode_seconds":first_encode_seconds,"queue_bytes":encoded.bytes.len(),"schema_bytes":schema_bytes,"codecs":codecs,"snapshot_seconds":snapshot_seconds,"snapshot_serialize_seconds":serialize_seconds,"snapshot_bytes":snapshot_bytes.len(),"reference":reference,"merged":snapshot,"prepared":prepared}),
        )?,
    )?;
    Ok(())
}

async fn publish(database: &str, config: Value) -> Result<Value> {
    use crate::core::{AggregationPublication, AggregationStore};
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(database)
        .await?;
    let store = crate::PgStore::new(pool.clone());
    let mut state = AccumulatorState::from_json(&config["state"])?;
    // Establish the same retained receiver used by the live aggregator.
    if let AccumulatorState::Gammaloop(receiver) = &mut state {
        receiver.observable_accumulator =
            Some(receiver.snapshot_bundle()?.into_accumulator_bundle()?);
        receiver.observable_batch = None;
        receiver.bundle = Default::default();
    }
    let mut timings = Vec::new();
    for target in config["targets"].as_array().expect("targets") {
        let run = target["run"].as_i64().expect("run") as i32;
        let task = target["task"].as_i64().expect("task");
        let (current, serialize) = duration(|| state.to_json());
        let started = Instant::now();
        store
            .publish_aggregation(
                run,
                task,
                AggregationPublication {
                    current: current?,
                    output: None,
                    publish_current: true,
                },
                0,
                1000.,
            )
            .await?;
        timings.push(json!({"run":run,"task":task,"serialize_seconds":serialize,"store_seconds":started.elapsed().as_secs_f64()}));
    }
    pool.close().await;
    Ok(json!({"samples":state.sample_count(),"publications":timings}))
}
