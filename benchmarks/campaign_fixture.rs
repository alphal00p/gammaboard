//! Emit deterministic scientific payloads for campaign scaling fixtures.
use gammaboard::{
    AccumulatorConfig, AccumulatorState, Batch, EvalBatchOptions, EvaluatorBatch, EvaluatorConfig,
    Point,
};
use serde_json::{Value, json};
fn main() -> anyhow::Result<()> {
    let config: EvaluatorConfig = serde_json::from_value(
        json!({"kind":"unit","continuous_dims":2,"value_coordinate":0,
        "observables":{"histograms":4,"bins":32,"filled_bins_per_sample":1,"vary_weights":false,"seed":42}}),
    )?;
    let mut evaluator = config.build()?;
    let mut outputs = Vec::new();
    for n in [32, 64, 96, 128] {
        let batch = Batch::from_iter(
            (0..n).map(|i| Point::new(vec![(i as f64 + 0.5) / n as f64, 0.5], vec![], 1.)),
        );
        let result = evaluator.eval_batch(
            &batch,
            &AccumulatorConfig::Gammaloop,
            EvalBatchOptions {
                require_training_values: false,
                stratification: None,
            },
        )?;
        // What a sampler publishes after merging the batch: a retained
        // observable receiver, not the evaluator's sparse delta.
        let mut state = AccumulatorState::from_config(&AccumulatorConfig::Gammaloop);
        state.merge(result.accumulator)?;
        if let AccumulatorState::Gammaloop(g) = &mut state {
            g.diagnostics.count_total = n;
            g.diagnostics.total_eval_time_ms = n as f64 * 4.;
            g.diagnostics.total_integrand_eval_time_ms = n as f64 * 3.;
        }
        outputs.push(
            json!({"samples":n,"raw":state.to_json()?,"persistent":state.to_persistent_json()?}),
        );
    }
    let sampler: gammaboard::core::SamplerPerformanceMetrics = serde_json::from_value(json!({
        "epoch":"fixture","node_uuid":"fixture","task_id":null,"report_sequence":0,"task_generation":0,
        "epoch_started_at":null,"progress_baseline":0,"busy":{"elapsed_seconds":0.,"compute_seconds":0.,"io_seconds":0.},
        "engine_diagnostics":null,"queue_config":json!({"target_batch_eval_ms":1000.,"max_batch_size":1024,"max_batches_per_tick":1,"max_insert_bundle_size":1,"max_concurrent_insert_tasks":1,"completed_batch_fetch_limit":8}),"target_pending_batches":null,
        "buffered_generated_samples":0,"checkpoint_state":"Ready","produced_batches_total":0,"produced_samples_total":0,"ingested_batches_total":0,"ingested_samples_total":0,
        "completed_samples_total":0,"completed_samples_per_second":0.08,"eta_seconds":null,"batch_size_current":32,"active_evaluator_count":1,"avg_evaluator_rss_bytes":null,"total_evaluator_rss_bytes":null,
        "sampler":{},"queue":{}}))?;
    let task: gammaboard::core::RunTaskSpec = serde_json::from_value(
        json!({"kind":"sample","publish_result":true,"stop_condition":{"max_samples":1000000000},
        "evaluator":{"config":config},"accumulator":{"config":"gammaloop"},"sampler":{"config":{"kind":"naive_monte_carlo","seed":42}}}),
    )?;
    println!(
        "{}",
        json!({"outputs":outputs,"evaluator":config,"domain":evaluator.domain(),"task":task,
        "sampler_metrics":sampler,"evaluator_metrics":gammaboard::core::EvaluatorPerformanceMetrics::default(),"extra":Value::Null})
    );
    Ok(())
}
