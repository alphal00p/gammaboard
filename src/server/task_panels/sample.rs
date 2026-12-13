use super::{
    TaskPanelContext, TaskPanelCurrentSourcePolicy, TaskPanelHistoryContext, TaskPanelProjector,
    panel_projector, panel_projector_with_source,
};
use crate::core::{
    AccumulatorConfig, DiscreteProjectionConfig, DiscreteProjectionNormalization, EngineError,
    NamedDiscreteProjection, SampleStopCondition,
};
use crate::evaluation::accumulator::DiscreteProjectionBinState;
use crate::evaluation::accumulator::metrics::ProjectedEstimate;
#[cfg(test)]
use crate::evaluation::evaluator::gammaloop::TrainingProjection;
use crate::evaluation::{AccumulatorState, GammaLoopDiagnostics, relative_error};
use crate::runners::queue::MIN_BATCH_SIZE;
use crate::server::panels::{
    PanelHistoryMode, PanelKind, PanelState, PanelWidth, PlotPoint, PlotSeries, PlotXAxis,
    TableStateOptions, TickBreakdownSegment, key_value, key_value_panel, multi_timeseries_panel,
    progress_panel, scalar_timeseries_panel_with_smoothing, sized_panel_spec,
    table_panel_with_payload, table_panel_with_payload_and_options, tick_breakdown_panel,
};
use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeMap;

pub(super) fn projectors(
    effective_accumulator_config: AccumulatorConfig,
) -> Vec<TaskPanelProjector> {
    let accumulator_config = effective_accumulator_config;
    let mut projectors = vec![
        sample_progress_projector(&accumulator_config),
        estimate_summary_projector(&accumulator_config),
        real_estimate_history_projector(&accumulator_config),
    ];
    if matches!(accumulator_config, AccumulatorConfig::Gammaloop) {
        projectors.push(imag_estimate_history_projector(&accumulator_config));
    }
    projectors.push(rsd_history_projector(&accumulator_config));
    if matches!(
        accumulator_config,
        AccumulatorConfig::Vector { .. } | AccumulatorConfig::Gammaloop
    ) {
        projectors.push(ess_history_projector(&accumulator_config));
        projectors.push(max_weight_summary_projector(&accumulator_config));
        projectors.push(max_weight_points_projector(&accumulator_config));
    }
    if matches!(accumulator_config, AccumulatorConfig::Gammaloop) {
        #[cfg(feature = "symbolica")]
        projectors.push(gammaloop_histogram_bundle_projector());
        projectors.push(gammaloop_evaluation_timing_projector());
        projectors.push(gammaloop_evaluation_diagnostics_projector());
    } else if let Some(projection_config) = accumulator_config.discrete_projections().cloned()
        && matches!(accumulator_config, AccumulatorConfig::Vector { .. })
    {
        projectors.push(discrete_projection_bundle_projector(
            accumulator_config.clone(),
            projection_config,
        ));
    }
    projectors.push(accumulator_summary_projector(
        "stratum_results",
        "Stratum results",
        PanelKind::Table,
        PanelWidth::Full,
        &accumulator_config,
        stratum_results_panel,
    ));
    projectors.push(super::strata::projector(accumulator_config));
    projectors
}

/// Projector that renders only the current accumulator (no history) by applying
/// `panel_fn` to `sample_accumulator`.
fn accumulator_summary_projector(
    panel_id: &'static str,
    label: &'static str,
    kind: PanelKind,
    width: PanelWidth,
    accumulator_config: &AccumulatorConfig,
    panel_fn: fn(AccumulatorState) -> Option<PanelState>,
) -> TaskPanelProjector {
    let accumulator_config = accumulator_config.clone();
    panel_projector_with_source(
        sized_panel_spec(panel_id, label, kind, PanelHistoryMode::None, width),
        TaskPanelCurrentSourcePolicy::PersistedFirst,
        move |ctx| Ok(sample_accumulator(ctx, &accumulator_config)?.and_then(panel_fn)),
        |_ctx| Ok(None),
    )
}

fn max_weight_summary_projector(accumulator_config: &AccumulatorConfig) -> TaskPanelProjector {
    accumulator_summary_projector(
        "max_weight_summary",
        "Max Weight Impact",
        PanelKind::KeyValue,
        PanelWidth::Full,
        accumulator_config,
        max_weight_summary_panel,
    )
}

fn max_weight_points_projector(accumulator_config: &AccumulatorConfig) -> TaskPanelProjector {
    accumulator_summary_projector(
        "max_weight_points",
        "Max Weight Points",
        PanelKind::Table,
        PanelWidth::Full,
        accumulator_config,
        max_weight_points_panel,
    )
}

fn sample_progress_projector(accumulator_config: &AccumulatorConfig) -> TaskPanelProjector {
    let accumulator_config = accumulator_config.clone();
    panel_projector_with_source(
        sized_panel_spec(
            "sample_progress",
            "Sample Progress",
            PanelKind::Progress,
            PanelHistoryMode::None,
            PanelWidth::Full,
        ),
        TaskPanelCurrentSourcePolicy::PersistedFirst,
        move |ctx| {
            let current = sample_progress_value(ctx);
            let eta_seconds = sample_eta_seconds(ctx, &accumulator_config)?;
            Ok(Some(progress_panel(
                "sample_progress",
                current,
                ctx.task
                    .task
                    .nr_expected_samples()
                    .map(|value| value as f64),
                Some("samples"),
                eta_seconds,
            )))
        },
        |_ctx| Ok(None),
    )
}

fn real_estimate_history_projector(accumulator_config: &AccumulatorConfig) -> TaskPanelProjector {
    let current_config = accumulator_config.clone();
    let history_config = accumulator_config.clone();
    let width = if matches!(accumulator_config, AccumulatorConfig::Gammaloop) {
        PanelWidth::Half
    } else {
        PanelWidth::Full
    };
    panel_projector_with_source(
        sized_panel_spec(
            "real_estimate_history",
            estimate_label(accumulator_config),
            PanelKind::ScalarTimeseries,
            PanelHistoryMode::Append,
            width,
        ),
        TaskPanelCurrentSourcePolicy::PersistedFirst,
        move |ctx| {
            let target = run_target_from_json(ctx.run_target, ctx.run_target_error)
                .and_then(|target| target.component(&["real", "value"]));
            Ok(sample_accumulator(ctx, &current_config)?
                .and_then(real_estimate_history_panel)
                .map(|panel| with_scalar_target(panel, target)))
        },
        move |ctx| {
            Ok(decode_history_observable(ctx, &history_config)?
                .and_then(real_estimate_history_panel))
        },
    )
}

fn imag_estimate_history_projector(accumulator_config: &AccumulatorConfig) -> TaskPanelProjector {
    let current_config = accumulator_config.clone();
    let history_config = accumulator_config.clone();
    panel_projector_with_source(
        sized_panel_spec(
            "imag_estimate_history",
            "Imaginary Mean",
            PanelKind::ScalarTimeseries,
            PanelHistoryMode::Append,
            PanelWidth::Half,
        ),
        TaskPanelCurrentSourcePolicy::PersistedFirst,
        move |ctx| {
            let target = run_target_from_json(ctx.run_target, ctx.run_target_error)
                .and_then(|target| target.component(&["imag"]));
            Ok(sample_accumulator(ctx, &current_config)?
                .and_then(imag_estimate_history_panel)
                .map(|panel| with_scalar_target(panel, target)))
        },
        move |ctx| {
            Ok(decode_history_observable(ctx, &history_config)?
                .and_then(imag_estimate_history_panel))
        },
    )
}

fn rsd_history_projector(accumulator_config: &AccumulatorConfig) -> TaskPanelProjector {
    persisted_first_history_projector(
        "rsd_history",
        "RSD (primary estimate)",
        PanelKind::MultiTimeseries,
        accumulator_config.clone(),
        rsd_history_panel,
    )
}

fn ess_history_projector(accumulator_config: &AccumulatorConfig) -> TaskPanelProjector {
    persisted_first_history_projector(
        "ess_history",
        "Normalized ESS (training projection)",
        PanelKind::ScalarTimeseries,
        accumulator_config.clone(),
        ess_history_panel,
    )
}

fn persisted_first_history_projector<F>(
    panel_id: &'static str,
    label: &'static str,
    kind: PanelKind,
    accumulator_config: AccumulatorConfig,
    map_panel: F,
) -> TaskPanelProjector
where
    F: Fn(AccumulatorState) -> Option<PanelState> + Copy + Send + Sync + 'static,
{
    let current_config = accumulator_config.clone();
    let history_config = accumulator_config;
    panel_projector_with_source(
        sized_panel_spec(
            panel_id,
            label,
            kind,
            PanelHistoryMode::Append,
            PanelWidth::Half,
        ),
        TaskPanelCurrentSourcePolicy::PersistedFirst,
        move |ctx| Ok(sample_accumulator(ctx, &current_config)?.and_then(map_panel)),
        move |ctx| Ok(decode_history_observable(ctx, &history_config)?.and_then(map_panel)),
    )
}

fn estimate_summary_projector(accumulator_config: &AccumulatorConfig) -> TaskPanelProjector {
    let accumulator_config = accumulator_config.clone();
    panel_projector_with_source(
        sized_panel_spec(
            "estimate_summary",
            "Result",
            PanelKind::KeyValue,
            PanelHistoryMode::None,
            PanelWidth::Full,
        ),
        TaskPanelCurrentSourcePolicy::PersistedFirst,
        move |ctx| {
            let run_target = run_target_from_json(ctx.run_target, ctx.run_target_error);
            Ok(sample_accumulator(ctx, &accumulator_config)?
                .map(|accumulator| estimate_summary_panel(accumulator, run_target)))
        },
        |_ctx| Ok(None),
    )
}

/// Projector over the Gammaloop accumulator, applying `panel_fn` to both the
/// current and decoded-history observable.
fn gammaloop_panel_projector(
    panel_id: &'static str,
    label: &'static str,
    kind: PanelKind,
    panel_fn: fn(AccumulatorState) -> Option<PanelState>,
) -> TaskPanelProjector {
    panel_projector(
        sized_panel_spec(
            panel_id,
            label,
            kind,
            PanelHistoryMode::None,
            PanelWidth::Full,
        ),
        move |ctx| Ok(sample_accumulator(ctx, &AccumulatorConfig::Gammaloop)?.and_then(panel_fn)),
        move |ctx| {
            Ok(decode_history_observable(ctx, &AccumulatorConfig::Gammaloop)?.and_then(panel_fn))
        },
    )
}

#[cfg(feature = "symbolica")]
fn gammaloop_histogram_bundle_projector() -> TaskPanelProjector {
    gammaloop_panel_projector(
        "gammaloop_histogram_bundle",
        "Observables",
        PanelKind::Table,
        gammaloop_histogram_bundle_panel,
    )
}

fn discrete_projection_bundle_projector(
    accumulator_config: AccumulatorConfig,
    projection_config: DiscreteProjectionConfig,
) -> TaskPanelProjector {
    let current_accumulator_config = accumulator_config.clone();
    let history_accumulator_config = accumulator_config;
    let current_projection_config = projection_config.clone();
    let history_projection_config = projection_config;
    panel_projector(
        sized_panel_spec(
            "discrete_projection_bundle",
            "Discrete Projections",
            PanelKind::Table,
            PanelHistoryMode::None,
            PanelWidth::Full,
        ),
        move |ctx| {
            Ok(
                sample_accumulator(ctx, &current_accumulator_config)?.and_then(|accumulator| {
                    discrete_projection_bundle_panel(
                        accumulator,
                        &current_projection_config,
                        ctx.sampler_engine_diagnostics,
                    )
                }),
            )
        },
        move |ctx| {
            Ok(
                decode_history_observable(ctx, &history_accumulator_config)?.and_then(
                    |accumulator| {
                        discrete_projection_bundle_panel(
                            accumulator,
                            &history_projection_config,
                            None,
                        )
                    },
                ),
            )
        },
    )
}

fn gammaloop_evaluation_diagnostics_projector() -> TaskPanelProjector {
    gammaloop_panel_projector(
        "gammaloop_evaluation_diagnostics",
        "Evaluation Diagnostics",
        PanelKind::KeyValue,
        gammaloop_evaluation_diagnostics_panel,
    )
}

fn gammaloop_evaluation_timing_projector() -> TaskPanelProjector {
    gammaloop_panel_projector(
        "gammaloop_evaluation_timing",
        "GammaLoop time per sample",
        PanelKind::TickBreakdown,
        gammaloop_evaluation_timing_panel,
    )
}

fn sample_progress_value(ctx: &TaskPanelContext<'_>) -> f64 {
    ctx.task.nr_completed_samples.max(0) as f64
}

pub(super) fn sample_accumulator(
    ctx: &TaskPanelContext<'_>,
    accumulator_config: &AccumulatorConfig,
) -> Result<Option<AccumulatorState>, EngineError> {
    if let Some(accumulator) = ctx.source.accumulator() {
        if accumulator_matches_requested_config(accumulator, accumulator_config) {
            return Ok(Some(accumulator.clone()));
        }
        if ctx.source.persisted().is_none() {
            return Err(EngineError::build(format!(
                "accumulator type mismatch: expected {}, got {} and no persisted snapshot was available",
                config_label(accumulator_config),
                accumulator.kind_str()
            )));
        }
    }
    match ctx.source.persisted() {
        Some(persisted) => {
            decode_aggregate_persisted_accumulator(accumulator_config, persisted).map(Some)
        }
        None => Ok(None),
    }
}

fn accumulator_matches_requested_config(
    accumulator: &AccumulatorState,
    requested: &AccumulatorConfig,
) -> bool {
    match requested {
        AccumulatorConfig::Empty => matches!(accumulator, AccumulatorState::Empty(_)),
        AccumulatorConfig::Vector { .. } => matches!(
            accumulator,
            AccumulatorState::Vector(_) | AccumulatorState::Stratified(_)
        ),
        AccumulatorConfig::Gammaloop => accumulator.gammaloop().is_some(),
        AccumulatorConfig::FullVector { .. } => {
            matches!(accumulator, AccumulatorState::FullVector(_))
        }
    }
}

pub(super) fn decode_history_observable(
    ctx: &TaskPanelHistoryContext<'_>,
    accumulator_config: &AccumulatorConfig,
) -> Result<Option<AccumulatorState>, EngineError> {
    ctx.decoded
        .get_or_init(|| {
            decode_aggregate_persisted_accumulator(
                accumulator_config,
                &ctx.snapshot.persisted_output,
            )
        })
        .clone()
        .map(Some)
}

fn decode_aggregate_persisted_accumulator(
    config: &AccumulatorConfig,
    persisted: &JsonValue,
) -> Result<AccumulatorState, EngineError> {
    let state = AccumulatorState::from_json(persisted)?;
    if &state.config() != config
        || matches!(
            config,
            AccumulatorConfig::Empty | AccumulatorConfig::FullVector { .. }
        )
    {
        return Err(EngineError::build("history configuration mismatch"));
    }
    Ok(state)
}

fn estimate_label(accumulator_config: &AccumulatorConfig) -> &'static str {
    match accumulator_config {
        AccumulatorConfig::Empty => "Estimate",
        AccumulatorConfig::Vector {
            training_projection: crate::core::TrainingProjection::Norm,
            ..
        } => "Mean of per-sample norm (training projection)",
        AccumulatorConfig::Vector { .. } if accumulator_config.is_scalar() => "Mean",
        AccumulatorConfig::Vector { .. } => "Training projection mean",
        AccumulatorConfig::Gammaloop => "Real Mean",
        AccumulatorConfig::FullVector { .. } => "Estimate",
    }
}

fn config_label(config: &AccumulatorConfig) -> &'static str {
    match config {
        AccumulatorConfig::Empty => "empty",
        AccumulatorConfig::Vector { .. } => "vector",
        AccumulatorConfig::Gammaloop => "gammaloop",
        AccumulatorConfig::FullVector { .. } => "full_vector",
    }
}

fn real_estimate_history_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    if accumulator.sample_count() < MIN_BATCH_SIZE as i64 {
        return None;
    }
    let component = accumulator
        .gammaloop()
        .is_some()
        .then(|| "real".to_string());
    estimate_history_panel(&accumulator, component, "real_estimate_history")
}

fn imag_estimate_history_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    accumulator.gammaloop()?;
    estimate_history_panel(&accumulator, Some("imag".into()), "imag_estimate_history")
}

fn estimate_history_panel(
    accumulator: &AccumulatorState,
    component: Option<String>,
    name: &str,
) -> Option<PanelState> {
    if accumulator.sample_count() < MIN_BATCH_SIZE as i64 {
        return None;
    }
    let estimate = crate::evaluation::extract_accumulator_metric(
        accumulator,
        &crate::core::AccumulatorMetricSelector {
            name: crate::core::AccumulatorMetricName::Mean,
            component,
        },
    )
    .ok()??;
    Some(
        scalar_timeseries_panel_with_smoothing(
            name,
            vec![PlotPoint::estimate(&estimate)],
            Some(true),
        )
        .with_x_axis(PlotXAxis::CompletedSamples),
    )
}

fn result_components(accumulator: &AccumulatorState) -> Vec<String> {
    match accumulator {
        AccumulatorState::Stratified(state) => state.plan.components.clone(),
        _ => accumulator
            .pooled_vector()
            .map(|vector| vector.components.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default(),
    }
}

fn component_estimate(
    accumulator: &AccumulatorState,
    name: &str,
) -> Option<crate::core::MeasurementResult> {
    crate::evaluation::extract_accumulator_metric(
        accumulator,
        &crate::core::AccumulatorMetricSelector {
            name: crate::core::AccumulatorMetricName::Mean,
            component: Some(name.into()),
        },
    )
    .ok()
    .flatten()
}

fn component_rsd(accumulator: &AccumulatorState, name: &str) -> Option<f64> {
    let estimate = component_estimate(accumulator, name)?;
    Some(estimate.uncertainty? / estimate.value.abs() * (estimate.sample_count as f64).sqrt())
}

fn training_ess(accumulator: &AccumulatorState) -> Option<f64> {
    if accumulator.sample_count() == 0 {
        return None;
    }
    match accumulator {
        AccumulatorState::Stratified(state) => state.training_ess(),
        AccumulatorState::Vector(state) => state
            .partition
            .as_ref()
            .map_or_else(|| Some(state.ess()), |p| p.training_ess()),
        AccumulatorState::Gammaloop(state) => state
            .estimate
            .partition
            .as_ref()
            .map_or_else(|| state.ess(), |p| p.training_ess()),
        _ => None,
    }
}

fn training_projection_label(accumulator: &AccumulatorState) -> String {
    let gammaloop = match accumulator {
        AccumulatorState::Gammaloop(state) => Some(state.as_ref()),
        AccumulatorState::Stratified(state) => state.pooled.as_deref(),
        _ => None,
    };
    if let Some(state) = gammaloop {
        return state.training_projection.label().into();
    }
    match accumulator.config() {
        AccumulatorConfig::Vector {
            training_projection,
            ..
        } => match training_projection {
            crate::core::TrainingProjection::Component { name } => name,
            crate::core::TrainingProjection::Norm => "norm".into(),
        },
        _ => "unavailable".into(),
    }
}

fn rsd_history_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    if accumulator.sample_count() < MIN_BATCH_SIZE as i64 {
        return None;
    }
    let statistics =
        crate::evaluation::accumulator::SamplingStatistics::from_accumulator(&accumulator)?;
    let series = result_components(&accumulator)
        .into_iter()
        .filter_map(|name| {
            let rsd = component_rsd(&accumulator, &name).filter(|value| value.is_finite())?;
            Some(PlotSeries {
                id: name.clone(),
                label: name.clone(),
                color: None,
                smooth: Some(false),
                points: vec![PlotPoint::timeseries(
                    accumulator.sample_count() as f64,
                    rsd,
                    statistics
                        .components
                        .get(&name)
                        .and_then(|s| s.rsd_stderr(statistics.samples)),
                )],
            })
        })
        .collect::<Vec<_>>();
    if series.is_empty() {
        return None;
    }
    Some(multi_timeseries_panel("rsd_history", series).with_x_axis(PlotXAxis::CompletedSamples))
}

fn ess_history_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    if accumulator.sample_count() < MIN_BATCH_SIZE as i64 {
        return None;
    }
    Some(
        scalar_timeseries_panel_with_smoothing(
            "ess_history",
            vec![PlotPoint::timeseries(
                accumulator.sample_count() as f64,
                training_ess(&accumulator)?,
                crate::evaluation::accumulator::SamplingStatistics::from_accumulator(&accumulator)
                    .and_then(|s| s.ess_stderr()),
            )],
            Some(false),
        )
        .with_x_axis(PlotXAxis::CompletedSamples),
    )
}

fn estimate_summary_panel(
    accumulator: AccumulatorState,
    run_target: Option<crate::core::target::RunTarget>,
) -> PanelState {
    key_value_panel(
        "estimate_summary",
        base_estimate_summary_entries(&accumulator, run_target),
    )
}

fn max_weight_summary_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    let projection = &accumulator.pooled_vector()?.projection().state;
    let mut entries = vec![
        key_value(
            "max_weight_impact",
            "Projection Impact",
            projection.max_weight_impact(),
        ),
        key_value(
            "max_weighted_positive",
            "Projection Max +",
            projection.max_weighted_positive,
        ),
        key_value(
            "max_weighted_negative",
            "Projection Max -",
            projection.max_weighted_negative,
        ),
    ];
    if matches!(accumulator, AccumulatorState::Stratified(_)) {
        entries.push(key_value(
            "weight_basis",
            "Weight basis",
            "Full sampling weights (pooled)",
        ));
    }
    Some(key_value_panel("max_weight_summary", entries))
}

fn max_weight_points_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    let columns = vec![
        "Component".to_string(),
        "Sign".to_string(),
        "Returned integrand".to_string(),
        "Max Weighted Value".to_string(),
        "Impact".to_string(),
        "Point".to_string(),
    ];
    let mut rows = Vec::new();
    if let AccumulatorState::Stratified(state) = &accumulator {
        for (k, stratum) in state.strata.iter().enumerate() {
            let prefix = state
                .plan
                .partition
                .prefix(k)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            for (j, name) in state.plan.components.iter().enumerate() {
                for (sign, sample) in [
                    ("+", &stratum.extrema[j].positive),
                    ("-", &stratum.extrema[j].negative),
                ] {
                    if let Some((value, point)) = sample {
                        let denom = stratum.mean[j].abs() * stratum.attempts as f64;
                        push_max_weight_row(
                            &mut rows,
                            &format!("{name} ({prefix})"),
                            sign,
                            *value,
                            (denom > 0.).then(|| value.abs() / denom),
                            Some(point),
                        );
                    }
                }
            }
        }
    } else {
        let estimate = accumulator.pooled_vector()?;
        for component in &estimate.components {
            let impact =
                (component.state.mean() != 0.0).then(|| component.state.max_weight_impact());
            push_max_weight_row(
                &mut rows,
                &component.name,
                "+",
                component.state.max_weighted_positive,
                impact,
                component.state.max_weighted_positive_sample.as_ref(),
            );
            push_max_weight_row(
                &mut rows,
                &component.name,
                "-",
                component.state.max_weighted_negative,
                impact,
                component.state.max_weighted_negative_sample.as_ref(),
            );
        }
    }
    Some(table_panel_with_payload(
        "max_weight_points",
        columns,
        rows,
        Some(
            json!({ "weight_basis": if matches!(accumulator, AccumulatorState::Stratified(_)) { Some("Conditional contribution: p_s * W * f; impact is relative to the stratum mean") } else { None }, "column_formats": {
                "Returned integrand": "scientific",
                "Max Weighted Value": "scientific",
                "Impact": "scientific",
            }}),
        ),
    ))
}

fn push_max_weight_row(
    rows: &mut Vec<Vec<JsonValue>>,
    component: &str,
    sign: &str,
    max_weighted_value: f64,
    impact: Option<f64>,
    point: Option<&crate::evaluation::batch::DiagnosticSample>,
) {
    if point.is_none() && max_weighted_value == 0.0 {
        return;
    }
    let (integrand, _) = integrand_and_jacobian_for_component(point, component);
    rows.push(vec![
        JsonValue::String(component.to_string()),
        JsonValue::String(sign.to_string()),
        json_number_or_na(integrand),
        JsonValue::from(max_weighted_value),
        json!(impact),
        point_value(point),
    ]);
}

fn integrand_and_jacobian_for_component(
    point: Option<&crate::evaluation::batch::DiagnosticSample>,
    component: &str,
) -> (Option<f64>, Option<f64>) {
    let Some(point) = point else {
        return (None, None);
    };
    let Some(evaluation) = point.evaluation.as_ref() else {
        return (None, None);
    };
    let integrand = match component {
        "real" | "re" | "scalar" => Some(evaluation.integrand_value_re),
        "imag" | "im" => Some(evaluation.integrand_value_im),
        _ => None,
    };
    (integrand, evaluation.parameterization_jacobian)
}

fn json_number_or_na(value: Option<f64>) -> JsonValue {
    match value {
        Some(number) if number.is_finite() => JsonValue::from(number),
        _ => JsonValue::String("n/a".to_string()),
    }
}

pub(crate) fn point_value(point: Option<&crate::evaluation::batch::DiagnosticSample>) -> JsonValue {
    match point {
        Some(point) => json!({
            "kind": "sample_point",
            "discrete": point.point.discrete,
            "continuous": point.point.continuous,
            "sampling_weight": point.point.factor_value("sampler_weight"),
            "parameterization_jacobian": point.evaluation.as_ref().and_then(|evaluation| evaluation.parameterization_jacobian),
            "total_weight": point.point.total_weight(),
            "stratum": point.stratum,
        }),
        None => json!("n/a"),
    }
}

fn diagnostic_ratio(value: f64) -> JsonValue {
    if value.is_infinite() && value.is_sign_positive() {
        json!("∞")
    } else if value.is_finite() {
        json!(value)
    } else {
        json!("undefined")
    }
}

fn base_estimate_summary_entries(
    accumulator: &AccumulatorState,
    run_target: Option<crate::core::target::RunTarget>,
) -> Vec<crate::server::panels::KeyValueEntry> {
    let stratified = matches!(accumulator, AccumulatorState::Stratified(_));
    let estimator = if stratified {
        crate::core::EstimateKind::Stratified
    } else {
        crate::core::EstimateKind::Pooled
    };
    let mut entries = vec![
        key_value("count", "Samples", accumulator.sample_count()),
        key_value(
            "estimator",
            "Estimator",
            if stratified { "stratified" } else { "pooled" },
        ),
    ];
    for name in result_components(accumulator) {
        let estimate = component_estimate(accumulator, &name);
        entries.push(key_value(&format!("component_{name}_mean"), &format!("{name} Mean"), json!({
            "kind": "estimate", "value": estimate.as_ref().map(|e| e.value),
            "error": estimate.as_ref().and_then(|e| e.uncertainty), "estimator": estimator,
            "pooled": estimate.as_ref().and_then(|e| e.pooled.clone()), "sample_count": accumulator.sample_count(),
        })));
        let absolute = crate::evaluation::extract_accumulator_metric(
            accumulator,
            &crate::core::AccumulatorMetricSelector {
                name: crate::core::AccumulatorMetricName::AbsMean,
                component: Some(name.clone()),
            },
        )
        .ok()
        .flatten();
        entries.push(key_value(
            &format!("component_{name}_mean_abs"),
            &format!("|{name}| Mean"),
            json!({
                "kind": "estimate", "value": absolute.as_ref().map(|e| e.value),
                "error": absolute.as_ref().and_then(|e| e.uncertainty), "estimator": estimator,
                "sample_count": accumulator.sample_count(),
            }),
        ));
        if let Some(target) = run_target
            .as_ref()
            .and_then(|t| t.integrand_component(&name))
        {
            entries.push(match &estimate {
                Some(estimate) => target_comparison_entry(
                    &format!("target_comparison_{name}"),
                    &format!("{name} vs Target"),
                    estimate.value,
                    estimate.uncertainty,
                    target,
                    estimator,
                ),
                None => key_value(
                    &format!("target_comparison_{name}"),
                    &format!("{name} vs Target"),
                    "unavailable",
                ),
            });
        }
        entries.push(key_value(
            &format!("component_{name}_rsd"),
            &format!("{name} RSD"),
            component_rsd(accumulator, &name)
                .map(diagnostic_ratio)
                .unwrap_or_else(|| json!("unavailable")),
        ));
    }
    if let AccumulatorState::FullVector(state) = accumulator {
        for component in &state.components {
            let values = state.component_values(component).unwrap_or_default();
            entries.push(key_value(
                &format!("{component}_min"),
                &format!("{component} Min"),
                values.iter().copied().reduce(f64::min),
            ));
            entries.push(key_value(
                &format!("{component}_max"),
                &format!("{component} Max"),
                values.iter().copied().reduce(f64::max),
            ));
        }
    } else {
        entries.push(key_value(
            "ess",
            "Normalized training ESS",
            training_ess(accumulator)
                .map(JsonValue::from)
                .unwrap_or_else(|| json!("unavailable")),
        ));
        entries.push(key_value(
            "training_projection",
            "Training projection",
            training_projection_label(accumulator),
        ));
        entries.push(key_value("diagnostics_basis", "Diagnostics", if stratified {
            "RSD = sqrt(N) × stratified standard error / |signed estimate|. ESS is the attempt-weighted average of per-stratum training ESS."
        } else {
            "RSD = sqrt(N) × standard error / |signed estimate|. ESS uses the weighted training projection, including zero contributions."
        }));
    }
    if !accumulator.uncertainty_ready() {
        entries.push(key_value(
            "uncertainty_status",
            "Uncertainty",
            "Unavailable: insufficient samples or stratum coverage",
        ));
    }
    entries.push(key_value("uncertainty_note", "Error interpretation", "Errors are estimated from observed samples. Rare large contributions can make either error optimistic; coverage thresholds do not certify reliability."));
    entries
}

fn stratum_results_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    let mut columns = vec![
        "Stratum",
        "Attempts",
        "Matches",
        "Probability",
        "Allocation",
        "Match fraction",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    let total = accumulator.sample_count() as f64;
    let (rows, description) = match &accumulator {
        AccumulatorState::Stratified(state) => {
            columns.extend(
                state
                    .plan
                    .components
                    .iter()
                    .map(|name| format!("{name} Estimate")),
            );
            columns.extend(["Training ESS".into(), "Uncertainty".into()]);
            let ess = state.training_ess_by_stratum();
            let rows = state.strata.iter().enumerate().map(|(k, stratum)| {
                let n = stratum.attempts;
                let mut row = vec![json!(state.plan.partition.prefix(k)), json!(n), json!(stratum.matches),
                    json!(state.plan.probabilities.as_ref().unwrap()[k]), json!((total > 0.0).then(|| n as f64 / total)),
                    json!((n > 0).then(|| stratum.matches as f64 / n as f64))];
                for j in 0..state.plan.components.len() {
                    row.push(json!({"kind":"estimate", "value": (n > 0).then_some(stratum.mean[j]),
                        "error": stratum.standard_error(j), "estimator":"stratified", "pooled":null, "sample_count":n}));
                }
                row.push(ess[k].map(JsonValue::from).unwrap_or_else(|| json!("unavailable")));
                row.push(json!(if stratum.matches == 0 { "No matches observed; a zero integral is not established" }
                    else if !stratum.uncertainty_ready() { "Insufficient coverage" } else { "Available" }));
                row
            }).collect();
            (
                rows,
                format!(
                    "Partition {}. Conditional contributions; each training ESS uses its assigned draws, including misses. Normalized ESS is in [0, 1].",
                    state.plan.id()
                ),
            )
        }
        _ => {
            let partition = accumulator.pooled_vector()?.partition.as_ref()?;
            columns.push("Training ESS".into());
            let ess = partition.training_ess_by_stratum();
            let rows = partition
                .partition
                .prefixes()
                .enumerate()
                .map(|(k, prefix)| {
                    let n = partition.attempts[k];
                    vec![
                        json!(prefix),
                        json!(n),
                        json!(partition.matches[k]),
                        JsonValue::Null,
                        json!((total > 0.0).then(|| n as f64 / total)),
                        json!((n > 0).then(|| partition.matches[k] as f64 / n as f64)),
                        ess[k]
                            .map(JsonValue::from)
                            .unwrap_or_else(|| json!("unavailable")),
                    ]
                })
                .collect();
            (rows, "Pooled training statistics. Exact stratum probabilities and conditional estimates are not queried during training.".into())
        }
    };
    Some(table_panel_with_payload(
        "stratum_results",
        columns,
        rows,
        Some(json!({"description":description})),
    ))
}

pub(super) fn run_target_from_json(
    target: Option<&JsonValue>,
    error: Option<&JsonValue>,
) -> Option<crate::core::target::RunTarget> {
    crate::core::target::RunTarget::parse(target, error)
        .ok()
        .flatten()
}

fn with_scalar_target(
    panel: PanelState,
    target: Option<crate::core::target::TargetComponent>,
) -> PanelState {
    match panel {
        PanelState::ScalarTimeseries {
            panel_id,
            x_axis,
            points,
            smooth,
            ..
        } => PanelState::ScalarTimeseries {
            panel_id,
            x_axis,
            points,
            smooth,
            target: target.map(|t| t.value),
            target_error: target.map(|t| t.error),
        },
        other => other,
    }
}

pub(super) fn target_comparison_entry(
    key: &str,
    label: &str,
    value: f64,
    error: impl Into<Option<f64>>,
    target: crate::core::target::TargetComponent,
    estimator: crate::core::EstimateKind,
) -> crate::server::panels::KeyValueEntry {
    let error = error.into();
    let comparison_error = error.map(|error| error.hypot(target.error));
    key_value(
        key,
        label,
        json!({
            "kind": "target_comparison",
            "estimator": estimator,
            "value": value,
            "error": error,
            "target": target.value,
            "target_error": target.error,
            "comparison_error": comparison_error,
            "delta_percent": delta_percent(value, target.value),
            "delta_sigma": comparison_error.map(|e| delta_sigma(value, e, target.value)),
        }),
    )
}

fn delta_sigma(value: f64, error: f64, target: f64) -> f64 {
    let sigma = error.abs();
    if sigma > 0.0 && sigma.is_finite() && value.is_finite() && target.is_finite() {
        (value - target) / sigma
    } else if (value - target).abs() == 0.0 {
        0.0
    } else {
        f64::INFINITY
    }
}

fn delta_percent(value: f64, target: f64) -> f64 {
    let denominator = target.abs();
    if denominator > 0.0 && denominator.is_finite() && value.is_finite() && target.is_finite() {
        (value - target) / denominator * 100.0
    } else if (value - target).abs() == 0.0 {
        0.0
    } else {
        f64::INFINITY
    }
}

fn sample_eta_seconds(
    ctx: &TaskPanelContext<'_>,
    accumulator_config: &AccumulatorConfig,
) -> Result<Option<f64>, EngineError> {
    let Some(stop_condition) = ctx.task.task.sample_stop_condition() else {
        return Ok(None);
    };
    if let Some(eta_seconds) = ctx.eta_seconds {
        return Ok(Some(eta_seconds));
    }
    let accumulator = sample_accumulator(ctx, accumulator_config)?;
    let projected = accumulator
        .as_ref()
        .map(|state| {
            crate::evaluation::accumulator::metrics::estimate_for_stop(
                state,
                stop_condition.metric.as_ref(),
                ctx.completed_samples_per_second,
            )
        })
        .transpose()?
        .flatten();
    let eta_seconds = estimate_eta_seconds(
        stop_condition,
        projected,
        ctx.task.nr_completed_samples,
        ctx.completed_samples_per_second,
    );
    Ok(eta_seconds)
}

fn estimate_eta_seconds(
    stop_condition: &SampleStopCondition,
    projected: Option<ProjectedEstimate>,
    completed_samples: i64,
    completed_samples_per_second: Option<f64>,
) -> Option<f64> {
    let rate = completed_samples_per_second.filter(|value| value.is_finite() && *value > 0.0)?;
    let completed_samples = completed_samples.max(0) as f64;
    let mut etas = Vec::new();
    if let Some(max_samples) = stop_condition.max_samples {
        let remaining = (max_samples as f64 - completed_samples).max(0.0);
        etas.push(remaining / rate);
    }
    if let (Some(target), Some(projected)) = (stop_condition.absolute_error, projected) {
        if projected.error <= target {
            etas.push(0.0);
        } else if completed_samples > 0.0 && projected.error.is_finite() && target.is_finite() {
            let required_total = completed_samples * (projected.error / target).powi(2);
            let remaining = (required_total - completed_samples).max(0.0);
            etas.push(remaining / rate);
        }
    }
    if let (Some(target), Some(projected)) = (stop_condition.relative_error, projected) {
        let current_relative = relative_error(projected.value, projected.error);
        if current_relative <= target {
            etas.push(0.0);
        } else if completed_samples > 0.0 && current_relative.is_finite() && target.is_finite() {
            let required_total = completed_samples * (current_relative / target).powi(2);
            let remaining = (required_total - completed_samples).max(0.0);
            etas.push(remaining / rate);
        }
    }
    etas.into_iter().reduce(f64::min)
}

#[cfg(feature = "symbolica")]
fn gammaloop_histogram_bundle_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    let mut payload = crate::services::results::observable_payload(&accumulator)?;
    if payload["histograms"]
        .as_object()
        .is_some_and(|histograms| histograms.is_empty())
    {
        payload["empty_message"] = json!(
            "No observables have been recorded. Check that observable definitions were saved in the GammaLoop state before starting this task."
        );
    }
    if let JsonValue::Object(payload) = &mut payload {
        payload.insert(
            "actions".to_string(),
            json!({
                "export": true,
            }),
        );
    }

    super::observable::histogram_bundle_panel("gammaloop_histogram_bundle", "Observables", payload)
}

fn discrete_projection_bundle_panel(
    accumulator: AccumulatorState,
    config: &DiscreteProjectionConfig,
    sampler_engine_diagnostics: Option<&JsonValue>,
) -> Option<PanelState> {
    let discrete_mass = sampler_engine_diagnostics.and_then(discrete_mass_cache);
    let payload = match &accumulator {
        AccumulatorState::Vector(state) => {
            vector_discrete_projection_payload(state, config, discrete_mass.as_ref())
        }
        _ => return None,
    };
    let payload = match payload {
        Ok(payload) => payload,
        Err(err) => {
            return Some(key_value_panel(
                "discrete_projection_bundle",
                vec![key_value("error", "Error", err)],
            ));
        }
    };
    let projections = payload
        .get("histograms")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    let rows = projections
        .iter()
        .map(|(name, projection)| {
            let bins = projection
                .get("bins")
                .and_then(JsonValue::as_array)
                .map(|bins| bins.len())
                .unwrap_or_default();
            vec![
                JsonValue::String(name.clone()),
                projection
                    .get("title")
                    .and_then(JsonValue::as_str)
                    .map(JsonValue::from)
                    .unwrap_or(JsonValue::Null),
                JsonValue::from(bins as i64),
            ]
        })
        .collect::<Vec<_>>();

    let row_keys = projections.keys().cloned().collect::<Vec<_>>();
    Some(table_panel_with_payload_and_options(
        "discrete_projection_bundle",
        vec!["Name".to_string(), "Title".to_string(), "Bins".to_string()],
        rows,
        Some(payload),
        TableStateOptions {
            visible_column_indices: vec![1, 2],
            row_keys: Some(row_keys),
        },
    ))
}

fn vector_discrete_projection_payload(
    state: &crate::evaluation::VectorAccumulatorState,
    config: &DiscreteProjectionConfig,
    discrete_mass: Option<&DiscreteMassCache>,
) -> Result<JsonValue, String> {
    let mut projections = serde_json::Map::new();
    for (stream_name, component) in state.streams() {
        if !discrete_projection_includes_stream(config, stream_name) {
            continue;
        }
        for item in &config.items {
            let name = format!("{}.{}", item.name, stream_name);
            projections.insert(
                name.clone(),
                json!({
                    "title": name,
                    "type_description": discrete_projection_description(item),
                    "metric_descriptors": discrete_projection_metric_descriptors(),
                    "views": discrete_projection_histogram_views(discrete_mass.is_some()),
                    "controls": discrete_projection_histogram_controls(),
                    "bins": scalar_projected_bins(
                        &component.discrete_bins,
                        item,
                        &name,
                        config.normalization,
                        component.count,
                        config.bin_limit(),
                        discrete_mass
                    )?,
                }),
            );
        }
    }
    Ok(json!({
        "primary_histogram_name": projections.keys().next().cloned(),
        "expands_to": {
            "kind": "histogram",
            "source": "selected_row",
        },
        "actions": {
            "export": false,
            "upload_bundle": false,
        },
        "histograms": projections,
    }))
}

fn discrete_projection_includes_stream(config: &DiscreteProjectionConfig, stream: &str) -> bool {
    config.streams.is_empty() || config.streams.iter().any(|candidate| candidate == stream)
}

fn discrete_projection_histogram_controls() -> JsonValue {
    json!({
        "scale": true,
        "x_scale": false,
        "pdf_cdf": false,
        "ratio": false,
        "relative_error": true,
        "export": true,
        "reset_view": true,
        "upload_bundle": false,
        "compare_bundles": false,
        "sort": true,
    })
}

fn discrete_projection_metric_descriptors() -> JsonValue {
    json!({
        "value": {
            "label": "Value",
            "short_label": "value",
            "format": "scientific",
        },
        "error": {
            "label": "Absolute Error",
            "short_label": "abs error",
            "format": "scientific",
        },
        "relative_error": {
            "label": "Relative Error",
            "short_label": "rel error",
            "format": "scientific",
        },
        "pdf": {
            "label": "PDF",
            "short_label": "pdf",
            "format": "scientific",
        },
        "pdf_scaled_value": {
            "label": "PDF x <|I|>",
            "short_label": "pdf x <|I|>",
            "format": "scientific",
        },
        "value_pdf_mismatch": {
            "label": "Value - PDF x <|I|>",
            "short_label": "delta",
            "format": "scientific",
        },
        "value_pdf_mismatch_abs": {
            "label": "|Value - PDF x <|I|>|",
            "short_label": "|delta|",
            "format": "scientific",
        },
        "contribution": {
            "label": "Contribution",
            "short_label": "contribution",
            "format": "scientific",
        },
        "conditional_mean": {
            "label": "Conditional Mean",
            "short_label": "conditional mean",
            "format": "scientific",
        },
        "contribution_fraction": {
            "label": "Contribution / <|I|>",
            "short_label": "contribution / <|I|>",
            "format": "scientific",
        },
        "fraction_pdf_mismatch": {
            "label": "Contribution / <|I|> - PDF",
            "short_label": "delta",
            "format": "scientific",
        },
        "error_contribution": {
            "label": "Error Contribution",
            "short_label": "error contribution",
            "format": "scientific",
        }
    })
}

fn discrete_projection_histogram_views(include_pdf_views: bool) -> Vec<JsonValue> {
    let mut views = vec![json!({
        "id": "value",
        "label": "Value",
        "kind": "bar",
        "value_metric": "value",
        "error_metric": "error",
        "tooltip_metrics": ["value", "error"],
        "default": true,
    })];
    if include_pdf_views {
        views.extend([
            json!({
                "id": "pdf_compare",
                "label": "Compare PDF",
                "kind": "bar_with_marker",
                "value_metric": "value",
                "error_metric": "error",
                "marker_metric": "pdf_scaled_value",
                "delta_metric": "value_pdf_mismatch",
                "tooltip_metrics": ["value", "error", "pdf_scaled_value", "value_pdf_mismatch", "pdf"],
            }),
            json!({
                "id": "pdf_mismatch",
                "label": "PDF Mismatch",
                "kind": "bar",
                "value_metric": "value_pdf_mismatch",
                "label_metric": "value_pdf_mismatch",
                "tooltip_metrics": ["value_pdf_mismatch", "pdf_scaled_value", "value", "pdf"],
            }),
            json!({
                "id": "share",
                "label": "Share vs PDF",
                "kind": "bar_with_marker",
                "value_metric": "contribution_fraction",
                "marker_metric": "pdf",
                "delta_metric": "fraction_pdf_mismatch",
                "tooltip_metrics": ["contribution_fraction", "pdf", "fraction_pdf_mismatch"],
            }),
        ]);
    }
    views
}

fn scalar_projected_bins(
    bins: &BTreeMap<String, DiscreteProjectionBinState>,
    item: &NamedDiscreteProjection,
    projection_name: &str,
    normalization: DiscreteProjectionNormalization,
    total_count: i64,
    bin_limit: usize,
    discrete_mass: Option<&DiscreteMassCache>,
) -> Result<Vec<JsonValue>, String> {
    let mut projected = BTreeMap::<Vec<i64>, DiscreteProjectionBinState>::new();
    for bin in bins.values() {
        if !matches_fixed_dims(&bin.discrete, item)? {
            continue;
        }
        let Some(key) = projection_key(&bin.discrete, item)? else {
            continue;
        };
        if let Some(current) = projected.get_mut(&key) {
            crate::evaluation::Accumulator::merge(&mut current.state, bin.state.clone())
                .map_err(|err| err.to_string())?;
        } else {
            projected.insert(
                key.clone(),
                DiscreteProjectionBinState {
                    discrete: key,
                    state: bin.state.clone(),
                },
            );
        }
        reject_bin_explosion(projected.len(), bin_limit, &item.name)?;
    }
    let total_abs_contribution = projected
        .values()
        .map(|bin| bin.contribution_mean(total_count).abs())
        .sum::<f64>();
    Ok(projected
        .values()
        .enumerate()
        .map(|(index, bin)| {
            let pdf_cache_available = discrete_mass.is_some();
            let pdf = discrete_mass.and_then(|cache| cache.get(projection_name, &bin.discrete));
            let pdf_status = if pdf.is_some() {
                "available"
            } else if pdf_cache_available {
                "unspecified"
            } else {
                "unavailable"
            };
            let value = scalar_bin_value(bin, normalization, total_count);
            let error = scalar_bin_error(bin, normalization, total_count);
            let relative_error = if value != 0.0 {
                error.map(|error| (error / value).abs())
            } else {
                None
            };
            let error_contribution = error.map(|error| error * error);
            let contribution = bin.contribution_mean(total_count);
            let contribution_error = bin.contribution_stderr(total_count);
            let pdf_scaled_value = pdf.map(|pdf| pdf * total_abs_contribution);
            let value_pdf_mismatch = pdf_scaled_value.map(|scaled| value - scaled);
            let value_pdf_mismatch_abs = value_pdf_mismatch.map(f64::abs);
            let contribution_fraction = if total_abs_contribution > 0.0 {
                Some(contribution / total_abs_contribution)
            } else {
                None
            };
            let fraction_pdf_mismatch =
                contribution_fraction.and_then(|fraction| pdf.map(|pdf| fraction - pdf));
            json!({
                "start": index as f64,
                "stop": index as f64 + 1.0,
                "value": value,
                "error": error,
                "pdf": pdf,
                "pdf_status": pdf_status,
                "pdf_scaled_value": pdf_scaled_value,
                "value_pdf_mismatch": value_pdf_mismatch,
                "relative_error": relative_error,
                "error_contribution": error_contribution,
                "metrics": {
                    "value": {
                        "value": value,
                        "error": error,
                    },
                    "contribution": {
                        "value": contribution,
                        "error": contribution_error,
                    },
                    "conditional_mean": {
                        "value": bin.mean(),
                        "error": bin.stderr(),
                    },
                    "pdf": {
                        "value": pdf,
                    },
                    "pdf_scaled_value": {
                        "value": pdf_scaled_value,
                    },
                    "value_pdf_mismatch": {
                        "value": value_pdf_mismatch,
                    },
                    "value_pdf_mismatch_abs": {
                        "value": value_pdf_mismatch_abs,
                    },
                    "contribution_fraction": {
                        "value": contribution_fraction,
                    },
                    "fraction_pdf_mismatch": {
                        "value": fraction_pdf_mismatch,
                    },
                    "error_contribution": {
                        "value": error_contribution,
                    },
                },
                "label": projection_key_label(&bin.discrete),
                "bin_id": index as i64,
            })
        })
        .collect())
}

fn scalar_bin_value(
    bin: &DiscreteProjectionBinState,
    normalization: DiscreteProjectionNormalization,
    total_count: i64,
) -> f64 {
    match normalization {
        DiscreteProjectionNormalization::Contribution => bin.contribution_mean(total_count),
        DiscreteProjectionNormalization::ConditionalMean => bin.mean(),
    }
}

fn scalar_bin_error(
    bin: &DiscreteProjectionBinState,
    normalization: DiscreteProjectionNormalization,
    total_count: i64,
) -> Option<f64> {
    match normalization {
        DiscreteProjectionNormalization::Contribution => bin.contribution_stderr(total_count),
        DiscreteProjectionNormalization::ConditionalMean => bin.stderr(),
    }
}

fn matches_fixed_dims(discrete: &[i64], item: &NamedDiscreteProjection) -> Result<bool, String> {
    for (raw_dim, fixed_value) in &item.fixed_dims {
        let dim = raw_dim.parse::<usize>().map_err(|_| {
            format!(
                "discrete projection '{}' fixed dimension '{}' is not a non-negative integer dimension index",
                item.name, raw_dim
            )
        })?;
        let Some(actual) = discrete.get(dim) else {
            return Ok(false);
        };
        if actual != fixed_value {
            return Ok(false);
        }
    }
    Ok(true)
}

fn projection_key(
    discrete: &[i64],
    item: &NamedDiscreteProjection,
) -> Result<Option<Vec<i64>>, String> {
    let mut key = Vec::with_capacity(item.dims.len());
    for dim in &item.dims {
        let Some(value) = discrete.get(*dim) else {
            return Ok(None);
        };
        key.push(*value);
    }
    Ok(Some(key))
}

fn reject_bin_explosion(count: usize, bin_limit: usize, name: &str) -> Result<(), String> {
    if count > bin_limit {
        Err(format!(
            "discrete projection '{name}' exceeds fixed bin limit {bin_limit}"
        ))
    } else {
        Ok(())
    }
}

fn discrete_projection_description(item: &NamedDiscreteProjection) -> String {
    let fixed = item
        .fixed_dims
        .iter()
        .map(|(dim, value)| format!("d{dim}={value}"))
        .collect::<Vec<_>>()
        .join(", ");
    if fixed.is_empty() {
        format!("dims={:?}", item.dims)
    } else {
        format!("dims={:?}; fixed {}", item.dims, fixed)
    }
}

fn projection_key_label(key: &[i64]) -> String {
    match key {
        [] => "all".to_string(),
        [value] => value.to_string(),
        values => format!("{values:?}"),
    }
}

struct DiscreteMassCache<'a> {
    projections: &'a serde_json::Map<String, JsonValue>,
}

impl DiscreteMassCache<'_> {
    fn get(&self, projection_name: &str, key: &[i64]) -> Option<f64> {
        self.projections
            .get(projection_name)
            .and_then(JsonValue::as_object)
            .and_then(|projection| projection.get(&discrete_mass_key(key)))
            .and_then(JsonValue::as_f64)
            .filter(|value| value.is_finite())
    }
}

fn discrete_mass_cache(diagnostics: &JsonValue) -> Option<DiscreteMassCache<'_>> {
    let cache = diagnostics.get("discrete_mass")?;
    if cache.get("schema").and_then(JsonValue::as_str) != Some("gammaboard-discrete-mass-v1") {
        return None;
    }
    Some(DiscreteMassCache {
        projections: cache.get("projections")?.as_object()?,
    })
}

fn discrete_mass_key(key: &[i64]) -> String {
    serde_json::to_string(key).unwrap_or_else(|_| "[]".to_string())
}

fn gammaloop_evaluation_diagnostics_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    let state = accumulator.gammaloop()?;
    Some(key_value_panel(
        "gammaloop_evaluation_diagnostics",
        gammaloop_diagnostics_entries(&state.diagnostics),
    ))
}

pub(crate) fn gammaloop_diagnostics_entries(
    diagnostics: &GammaLoopDiagnostics,
) -> Vec<crate::server::panels::KeyValueEntry> {
    if diagnostics.count_total == 0 {
        return vec![key_value(
            "availability",
            "Evaluation diagnostics",
            "Unavailable",
        )];
    }
    vec![
        key_value("count_total", "Evaluations", diagnostics.count_total),
        key_value(
            "count_double_precision",
            "Double Precision",
            diagnostics.count_double_precision,
        ),
        key_value(
            "count_quad_precision",
            "Quad Precision",
            diagnostics.count_quad_precision,
        ),
        key_value(
            "count_arb_precision",
            "Arb Precision",
            diagnostics.count_arb_precision,
        ),
        key_value(
            "promoted_to_quad_ratio",
            "Quad Fraction",
            diagnostics.promoted_to_quad_ratio(),
        ),
        key_value(
            "promoted_to_arb_ratio",
            "Arb Fraction",
            diagnostics.promoted_to_arb_ratio(),
        ),
        key_value("count_nan", "NaN", diagnostics.count_nan),
        key_value(
            "count_nan_or_unstable",
            "NaN Or Unstable",
            diagnostics.count_nan_or_unstable,
        ),
        key_value(
            "nan_or_unstable_ratio",
            "NaN/Unstable Fraction",
            diagnostics.nan_or_unstable_ratio(),
        ),
        key_value(
            "count_loop_momenta_escalated",
            "Loop Momenta Escalated",
            diagnostics.count_loop_momenta_escalated,
        ),
        key_value(
            "loop_momenta_escalated_ratio",
            "Escalation Fraction",
            diagnostics.loop_momenta_escalated_ratio(),
        ),
        key_value(
            "total_generated_events",
            "Generated Events",
            diagnostics.total_generated_events,
        ),
        key_value(
            "total_accepted_events",
            "Accepted Events",
            diagnostics.total_accepted_events,
        ),
        key_value(
            "canonical_sampling_preparation_ms",
            "Sampling preparation / eval (ms, within mapping)",
            json_number_or_na(
                diagnostics
                    .total_canonical_sampling_preparation_time_ms
                    .filter(|_| diagnostics.count_total > 0)
                    .map(|ms| ms / diagnostics.count_total as f64),
            ),
        ),
        key_value(
            "canonical_physical_preparation_ms",
            "Physical preparation / eval (ms, within physical evaluation)",
            json_number_or_na(
                diagnostics
                    .total_canonical_physical_preparation_time_ms
                    .filter(|_| diagnostics.count_total > 0)
                    .map(|ms| ms / diagnostics.count_total as f64),
            ),
        ),
        key_value(
            "accepted_event_ratio",
            "Accepted/Generated",
            diagnostics.accepted_event_ratio(),
        ),
    ]
}

fn gammaloop_evaluation_timing_panel(accumulator: AccumulatorState) -> Option<PanelState> {
    let state = accumulator.gammaloop()?;
    let diagnostics = &state.diagnostics;
    gammaloop_timing_panel(diagnostics)
}

pub(crate) fn gammaloop_timing_panel(diagnostics: &GammaLoopDiagnostics) -> Option<PanelState> {
    let total_eval_ms = diagnostics.avg_eval_time_ms();
    if !total_eval_ms.is_finite() || total_eval_ms <= 0.0 {
        return None;
    }

    let raw_parameterization = diagnostics.avg_parameterization_time_ms().max(0.0);
    let raw_integrand = diagnostics.avg_integrand_eval_time_ms().max(0.0);
    let raw_evaluator = diagnostics.avg_evaluator_eval_time_ms().max(0.0);
    let raw_events = diagnostics.avg_event_processing_time_ms().max(0.0);

    // Evaluator/event timings are nested inside physical time. Preparation
    // subsets stay in diagnostics; the remainder preserves the total denominator.
    let parameterization = raw_parameterization.min(total_eval_ms);
    let remaining_after_parameterization = (total_eval_ms - parameterization).max(0.0);
    let integrand = raw_integrand.min(remaining_after_parameterization);

    let nested_sum = raw_evaluator + raw_events;
    let nested_scale = if nested_sum > 0.0 {
        (integrand / nested_sum).min(1.0)
    } else {
        0.0
    };
    let evaluator = raw_evaluator * nested_scale;
    let events = raw_events * nested_scale;
    let integrand_core = (integrand - evaluator - events).max(0.0);

    let segments = vec![
        timing_segment(
            "parameterization",
            "Sampling map & channel partition",
            parameterization,
            "#0a9396",
        ),
        timing_segment(
            "integrand_core",
            "Other integrand work",
            integrand_core,
            "#ca6702",
        ),
        timing_segment(
            "evaluator",
            "Generated evaluator calls",
            evaluator,
            "#bb3e03",
        ),
        timing_segment("events", "Event processing", events, "#6d597a"),
        timing_segment(
            "other",
            "Unclassified GammaLoop time",
            remaining_after_parameterization - integrand,
            "#64748b",
        ),
    ]
    .into_iter()
    .filter(|segment| segment.value_ms.is_finite() && segment.value_ms > 0.0)
    .collect::<Vec<_>>();

    if segments.is_empty() {
        return None;
    }
    let segment_sum_ms: f64 = segments.iter().map(|segment| segment.value_ms).sum();
    if !segment_sum_ms.is_finite() || segment_sum_ms <= 0.0 {
        return None;
    }

    Some(tick_breakdown_panel(
        "gammaloop_evaluation_timing",
        total_eval_ms,
        segments,
    ))
}

fn timing_segment(key: &str, label: &str, value_ms: f64, color: &str) -> TickBreakdownSegment {
    TickBreakdownSegment {
        key: key.to_string(),
        label: label.to_string(),
        value_ms,
        color: color.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reference_errors_use_quadrature_without_changing_sampling_error() {
        let target = crate::core::target::TargetComponent {
            value: 1.0,
            error: 0.04,
        };
        let comparison = super::target_comparison_entry(
            "test",
            "Test",
            0.9,
            Some(0.03),
            target,
            crate::core::EstimateKind::Pooled,
        )
        .value;
        assert_eq!(comparison["error"], 0.03);
        assert_eq!(comparison["target_error"], 0.04);
        assert_eq!(comparison["comparison_error"], 0.05);
        assert!((comparison["delta_sigma"].as_f64().unwrap() + 2.0).abs() < 1e-12);
        assert!((comparison["delta_percent"].as_f64().unwrap() + 10.0).abs() < 1e-12);
        let unknown = super::target_comparison_entry(
            "test",
            "Test",
            0.9,
            None,
            target,
            crate::core::EstimateKind::Pooled,
        )
        .value;
        assert!(
            unknown["delta_sigma"].is_null(),
            "a target error cannot replace an unknown sampling error"
        );
        let exact = crate::core::target::TargetComponent {
            value: 1.0,
            error: 0.0,
        };
        let comparison = super::target_comparison_entry(
            "test",
            "Test",
            1.1,
            0.05,
            exact,
            crate::core::EstimateKind::Pooled,
        )
        .value;
        assert_eq!(comparison["comparison_error"], 0.05);
        assert!((comparison["delta_sigma"].as_f64().unwrap() - 2.0).abs() < 1e-12);
    }

    use super::*;
    use crate::Point;
    use crate::{VectorAccumulatorState, evaluation::ScalarAccumulatorState};

    #[tokio::test]
    #[ignore = "requires an isolated fresh PostgreSQL schema"]
    async fn vector_publication_history_decodes_shared_and_explicit_outputs() {
        use crate::core::{AggregationPublication, AggregationStore};
        let pool = sqlx::PgPool::connect(&std::env::var("GAMMABOARD_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let store = crate::PgStore::new(pool);
        let run: i32 =
            sqlx::query_scalar("INSERT INTO runs(name,point_spec) VALUES($1,'{}') RETURNING id")
                .bind(format!("vector-history-{}", uuid::Uuid::new_v4()))
                .fetch_one(store.pool())
                .await
                .unwrap();
        let task: i64 = sqlx::query_scalar("INSERT INTO run_tasks(run_id,name,sequence_nr,task,task_toml,state) VALUES($1,'train',0,'{\"kind\":\"sample\",\"publish_result\":false,\"stop_condition\":{\"max_samples\":100}}','', 'active') RETURNING id")
            .bind(run).fetch_one(store.pool()).await.unwrap();
        let mut vector = VectorAccumulatorState::from_config(
            vec!["value".into()],
            crate::TrainingProjection::component("value"),
            None,
            Default::default(),
        );
        for value in [1., 3.].into_iter().cycle().take(16) {
            vector
                .ingest_vector(&[value], &Point::new(vec![], vec![], 1.))
                .unwrap();
        }
        let state = AccumulatorState::Vector(vector);
        let config = state.config();
        for output in [None, Some(state.to_persistent_json().unwrap())] {
            store
                .publish_aggregation(
                    run,
                    task,
                    AggregationPublication {
                        current: state.to_json().unwrap(),
                        output,
                        publish_current: true,
                    },
                    1,
                    100.,
                )
                .await
                .unwrap();
        }
        let current = store.current_plot_observable(run).await.unwrap().unwrap();
        assert_eq!(current["kind"], "vector");
        assert_eq!(
            AccumulatorState::from_json(&current).unwrap().config(),
            config
        );
        let history = store.plot_history(run, task, None, 256).await.unwrap();
        assert_eq!(history.snapshots.len(), 2);
        assert!(
            history
                .snapshots
                .iter()
                .any(|s| s.persisted_output["kind"] == "vector")
        );
        assert!(
            history
                .snapshots
                .iter()
                .all(|s| s.persisted_output["kind"] == "vector")
        );
        let publications: i64 =
            sqlx::query_scalar("SELECT count(*) FROM task_publications WHERE run_id=$1")
                .bind(run)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(
            publications, 1,
            "both public encodings share one canonical generation"
        );
        for snapshot in history.snapshots {
            let restored =
                decode_aggregate_persisted_accumulator(&config, &snapshot.persisted_output)
                    .unwrap();
            assert_eq!(restored.sample_count(), 16);
            let PanelState::ScalarTimeseries { points, .. } =
                real_estimate_history_panel(restored).unwrap()
            else {
                panic!("mean history")
            };
            assert_eq!(points[0].x, 16.);
            assert_eq!(points[0].y, 2.);
            assert!(points[0].y_min.is_some() && points[0].y_max.is_some());
        }
        assert!(
            decode_aggregate_persisted_accumulator(&AccumulatorConfig::Gammaloop, &current)
                .is_err()
        );
        sqlx::query("DELETE FROM runs WHERE id=$1")
            .bind(run)
            .execute(store.pool())
            .await
            .unwrap();
        store.pool().close().await;
    }

    #[test]
    fn gammaloop_timing_keeps_the_full_evaluation_denominator() {
        let state = crate::evaluation::GammaLoopAccumulatorState {
            diagnostics: GammaLoopDiagnostics {
                count_total: 2,
                total_eval_time_ms: 20.0,
                total_parameterization_time_ms: 4.0,
                total_integrand_eval_time_ms: 12.0,
                total_evaluator_eval_time_ms: 8.0,
                total_event_processing_time_ms: 2.0,
                total_canonical_sampling_preparation_time_ms: Some(3.0),
                total_canonical_physical_preparation_time_ms: Some(1.0),
                ..Default::default()
            },
            ..Default::default()
        };
        let PanelState::TickBreakdown {
            total_ms, segments, ..
        } = gammaloop_evaluation_timing_panel(AccumulatorState::Gammaloop(Box::new(state)))
            .unwrap()
        else {
            panic!("timing breakdown")
        };
        assert_eq!(total_ms, 10.0);
        assert_eq!(
            segments.iter().map(|segment| segment.value_ms).sum::<f64>(),
            total_ms
        );
        assert_eq!(
            segments
                .iter()
                .find(|segment| segment.key == "other")
                .unwrap()
                .value_ms,
            2.0
        );
    }

    fn fixture_with_training_projection(
        mut accumulator: AccumulatorState,
        projection: TrainingProjection,
    ) -> AccumulatorState {
        if let AccumulatorState::Gammaloop(state) = &mut accumulator {
            state.training_projection = projection;
        }
        accumulator
    }

    fn complex_samples() -> AccumulatorState {
        let mut state = crate::evaluation::GammaLoopAccumulatorState::default();
        for values in [[3.0, 4.0], [-12.0, 5.0]].into_iter().cycle().take(16) {
            state
                .estimate
                .ingest_vector(&values, &Point::new(vec![], vec![], 1.0))
                .unwrap();
        }
        AccumulatorState::Gammaloop(Box::new(state))
    }

    #[test]
    fn max_weight_points_separate_raw_integrand_returned_jacobian_and_sampling_weight() {
        let mut point = Point::new(
            vec![0.9981234567890123, 1.2345678901234567e-8],
            vec![2],
            7.0,
        );
        let evaluation = crate::SampleEvaluation {
            integrand_value_re: 3.0,
            integrand_value_im: -4.0,
            parameterization_jacobian: Some(5.0),
        };
        point.add_weight_factor("transform_jacobian", 11.0);
        let mut state = crate::evaluation::GammaLoopAccumulatorState::default();
        state
            .estimate
            .ingest_vector_with_details(&[15.0, -20.0], &point, Some(&evaluation), None)
            .unwrap();
        // Read a persisted accumulator, as the panel does for existing runs.
        let accumulator = AccumulatorState::from_json(
            &AccumulatorState::Gammaloop(Box::new(state))
                .to_json()
                .unwrap(),
        )
        .unwrap();
        let PanelState::Table {
            columns,
            rows,
            payload,
            ..
        } = max_weight_points_panel(accumulator).unwrap()
        else {
            panic!("expected table")
        };
        assert_eq!(rows.len(), 2);
        assert!(!columns.iter().any(|column| column == "Top-level Jacobian"));
        assert!(payload.as_ref().unwrap()["weight_basis"].is_null());
        for (row, component, sign, integrand) in
            [(&rows[0], "real", "+", 3.0), (&rows[1], "imag", "-", -4.0)]
        {
            assert_eq!(row[0], component);
            assert_eq!(row[1], sign);
            assert_eq!(row[2], integrand);
            assert_eq!(row[3], integrand * 7.0 * 11.0 * 5.0);
            assert_eq!(row[4], 1.0);
            assert_eq!(row[5]["continuous"], json!(point.continuous));
            assert_eq!(row[5]["discrete"], json!([2]));
            assert_eq!(row[5]["sampling_weight"], 7.0);
            assert_eq!(row[5]["parameterization_jacobian"], 5.0);
        }
        for column in ["Returned integrand", "Max Weighted Value", "Impact"] {
            assert_eq!(
                payload.as_ref().unwrap()["column_formats"][column],
                "scientific"
            );
        }
        let mut retained = crate::DiagnosticSample {
            stratum: None,
            point,
            evaluation: Some(evaluation),
        };
        assert_eq!(
            integrand_and_jacobian_for_component(Some(&retained), "re").0,
            Some(3.0)
        );
        assert_eq!(
            integrand_and_jacobian_for_component(Some(&retained), "im").0,
            Some(-4.0)
        );
        retained.evaluation = None;
        retained
            .point
            .weight_factors
            .retain(|factor| factor.label == "transform_jacobian");
        assert_eq!(
            integrand_and_jacobian_for_component(Some(&retained), "real"),
            (None, None)
        );
        assert!(point_value(Some(&retained))["sampling_weight"].is_null());
    }

    #[test]
    fn compact_result_uses_signed_primary_rsd_and_training_ess() {
        for (projection, ess) in [
            (TrainingProjection::Real, 56.25 / 76.5),
            (TrainingProjection::Imag, 20.25 / 20.5),
            (TrainingProjection::Abs, 81.0 / 97.0),
        ] {
            let state = fixture_with_training_projection(complex_samples(), projection.clone());
            let entries = base_estimate_summary_entries(
                &state,
                run_target_from_json(Some(&json!(-4.0)), None),
            );
            let value = |key: &str| &entries.iter().find(|entry| entry.key == key).unwrap().value;
            assert_eq!(value("component_real_mean")["value"], -4.5);
            assert_eq!(value("component_imag_mean")["value"], 4.5);
            for name in ["real", "imag"] {
                let absolute = &value(&format!("component_{name}_mean_abs"));
                let component = state
                    .pooled_vector()
                    .unwrap()
                    .components
                    .iter()
                    .find(|c| c.name == name)
                    .unwrap();
                assert_eq!(absolute["value"], json!(component.state.mean_abs()));
                assert_eq!(absolute["error"], json!(component.state.mean_abs_stderr()));
            }
            assert_eq!(value("target_comparison_real")["target"], -4.0);
            assert!(
                (value("component_real_rsd").as_f64().unwrap()
                    - (16.0_f64 / 15.0).sqrt() * 7.5 / 4.5)
                    .abs()
                    < 1e-14
            );
            assert!((value("ess").as_f64().unwrap() - ess).abs() < 1e-14);
            assert_eq!(value("training_projection"), &json!(projection));
            let ess_index = entries.iter().position(|entry| entry.key == "ess").unwrap();
            assert_eq!(entries[ess_index + 1].key, "training_projection");
            assert_eq!(value("count"), 16);
            assert!(
                !entries.iter().any(|entry| entry.key.starts_with("stratum_")
                    || entry.key.starts_with("projection_"))
            );
        }
    }

    #[test]
    fn historical_rsd_tracks_signed_components_independently_of_training_projection() {
        for (projection, ess) in [
            (TrainingProjection::Real, 56.25 / 76.5),
            (TrainingProjection::Imag, 20.25 / 20.5),
            (TrainingProjection::Abs, 81.0 / 97.0),
        ] {
            let accumulator =
                fixture_with_training_projection(complex_samples(), projection.clone());
            let snapshot = crate::stores::TaskOutputSnapshot {
                sampler_uptime_ms: None,
                id: "1".into(),
                run_id: 1,
                task_id: "1".into(),
                persisted_output: accumulator.to_persistent_json().unwrap(),
                created_at: None,
            };
            let projectors = projectors(AccumulatorConfig::Gammaloop);
            let rsd = projectors
                .iter()
                .find(|p| p.spec().panel_id == "rsd_history")
                .unwrap()
                .history(&TaskPanelHistoryContext {
                    snapshot: &snapshot,
                    decoded: Default::default(),
                })
                .unwrap()
                .unwrap();
            let PanelState::MultiTimeseries { series, x_axis, .. } = rsd else {
                panic!("component RSD history")
            };
            assert_eq!(x_axis, PlotXAxis::CompletedSamples);
            for (name, expected) in [("real", 7.5 / 4.5), ("imag", 0.5 / 4.5)] {
                let point = &series.iter().find(|s| s.id == name).unwrap().points[0];
                assert!((point.y - expected * (16.0_f64 / 15.0).sqrt()).abs() < 1e-14);
                assert_eq!(point.x, 16.0);
                assert!(point.error.is_some_and(|e| e.is_finite() && e >= 0.0));
            }
            let PanelState::ScalarTimeseries { points, smooth, .. } =
                ess_history_panel(accumulator).unwrap()
            else {
                panic!("ESS history")
            };
            assert!((points[0].y - ess).abs() < 1e-14);
            assert_eq!(smooth, Some(false));
        }
        let unknown =
            fixture_with_training_projection(complex_samples(), TrainingProjection::AbsSq);
        assert_eq!(training_projection_label(&unknown), "abs_sq");
        assert!(rsd_history_panel(unknown.clone()).is_some());
        assert!(ess_history_panel(unknown).is_none());
    }

    #[test]
    fn ess_summary_metric_and_existing_history_use_dimensionless_values() {
        let configs = [
            AccumulatorConfig::Vector {
                components: vec!["value".into()],
                training_projection: crate::TrainingProjection::component("value"),
                discrete_projections: None,
                moments: Default::default(),
            },
            AccumulatorConfig::Vector {
                components: vec!["real".into(), "imag".into()],
                training_projection: crate::core::TrainingProjection::Norm,
                discrete_projections: None,
                moments: Default::default(),
            },
            AccumulatorConfig::Gammaloop,
        ];
        for config in configs {
            let mut accumulator = AccumulatorState::from_config(&config);
            let vector = match &mut accumulator {
                AccumulatorState::Vector(vector) => vector,
                AccumulatorState::Gammaloop(state) => &mut state.estimate,
                _ => unreachable!(),
            };
            let point = Point::new(vec![], vec![], 1.0);
            for value in [1.0, -3.0].into_iter().cycle().take(16) {
                let values = [value, 0.0];
                vector
                    .ingest_vector(&values[..vector.components.len()], &point)
                    .unwrap();
            }
            let entries = base_estimate_summary_entries(&accumulator, None);
            let projection = entries
                .iter()
                .find(|entry| entry.key == "training_projection")
                .unwrap();
            assert_eq!(
                projection.value,
                match &config {
                    AccumulatorConfig::Vector {
                        training_projection: crate::core::TrainingProjection::Component { name },
                        ..
                    } => json!(name),
                    AccumulatorConfig::Vector { .. } => json!("norm"),
                    _ => json!("abs"),
                }
            );
            let ess = entries
                .iter()
                .find(|entry| entry.key.ends_with("ess"))
                .unwrap();
            assert!(
                (ess.value
                    .as_f64()
                    .expect("numeric ESS, not percentage text")
                    - 0.8)
                    .abs()
                    < 1e-14
            );
            let selector = serde_json::from_value(json!({"name":"ess"})).unwrap();
            let metric = crate::evaluation::extract_accumulator_metric(&accumulator, &selector)
                .unwrap()
                .unwrap();
            assert!((metric.value - 0.8).abs() < 1e-14);
            assert_eq!(metric.sample_count, 16);

            // Existing history contains moments, with no stored ESS field.
            let snapshot = crate::stores::TaskOutputSnapshot {
                sampler_uptime_ms: None,
                id: "1".into(),
                run_id: 1,
                task_id: "1".into(),
                persisted_output: accumulator.to_persistent_json().unwrap(),
                created_at: None,
            };
            let projectors = projectors(config);
            for projector in projectors.iter().filter(|projector| {
                projector.spec().history == PanelHistoryMode::Append
                    && matches!(projector.spec().kind, PanelKind::ScalarTimeseries)
            }) {
                let panel = projector
                    .history(&TaskPanelHistoryContext {
                        snapshot: &snapshot,
                        decoded: Default::default(),
                    })
                    .unwrap()
                    .unwrap();
                // The mean's current view also adds a target; it must retain
                // the axis metadata used by the persisted history.
                let panel = with_scalar_target(
                    panel,
                    Some(crate::core::target::TargetComponent {
                        value: 0.5,
                        error: 0.0,
                    }),
                );
                let json = serde_json::to_value(&panel).unwrap();
                assert_eq!(json["x_axis"], "completed_samples");
                assert_eq!(json["points"][0]["x"], 16.0);
            }
            let projector = projectors
                .iter()
                .find(|p| p.spec().panel_id == "ess_history")
                .unwrap();
            assert_eq!(
                projector.spec().label,
                "Normalized ESS (training projection)"
            );
            assert_eq!(projector.spec().history, PanelHistoryMode::Append);
            let panel = projector
                .history(&TaskPanelHistoryContext {
                    snapshot: &snapshot,
                    decoded: Default::default(),
                })
                .unwrap()
                .unwrap();
            let PanelState::ScalarTimeseries { points, smooth, .. } = panel else {
                panic!("expected ESS timeseries");
            };
            assert_eq!(points.len(), 1);
            assert_eq!(points[0].x, 16.0);
            assert!((points[0].y - 0.8).abs() < 1e-14);
            assert_eq!(smooth, Some(false));
            assert_eq!(points[0].error, metric.uncertainty);
            assert_eq!(points[0].y_min.is_some(), metric.uncertainty.is_some());
            assert_eq!(points[0].y_max.is_some(), metric.uncertainty.is_some());
        }
        assert!(
            ess_history_panel(AccumulatorState::from_config(
                &crate::AccumulatorConfig::scalar()
            ))
            .is_none()
        );
    }

    fn discrete_bin(
        discrete: Vec<i64>,
        count: i64,
        sum_weighted_value: f64,
        sum_sq: f64,
    ) -> DiscreteProjectionBinState {
        DiscreteProjectionBinState {
            discrete,
            state: ScalarAccumulatorState {
                count,
                sum_weighted_value,
                sum_sq,
                ..ScalarAccumulatorState::plain()
            },
        }
    }

    fn scalar_projection_fixture() -> (
        BTreeMap<String, DiscreteProjectionBinState>,
        NamedDiscreteProjection,
    ) {
        let mut bins = BTreeMap::new();
        bins.insert("0".to_string(), discrete_bin(vec![0], 2, 6.0, 20.0));
        bins.insert("1".to_string(), discrete_bin(vec![1], 1, -3.0, 9.0));

        let item = NamedDiscreteProjection {
            name: "channel".to_string(),
            dims: vec![0],
            fixed_dims: BTreeMap::new(),
        };

        (bins, item)
    }

    fn projected_values(normalization: DiscreteProjectionNormalization) -> Vec<f64> {
        let (bins, item) = scalar_projection_fixture();
        let projected = scalar_projected_bins(&bins, &item, &item.name, normalization, 3, 16, None)
            .expect("project bins");
        assert_eq!(projected.len(), 2);
        projected
            .iter()
            .map(|bin| bin["value"].as_f64().expect("numeric bin value"))
            .collect::<Vec<_>>()
    }

    #[test]
    fn estimate_history_starts_at_first_non_empty_accumulator() {
        let mut vector = VectorAccumulatorState::from_config(
            vec!["value".into()],
            crate::TrainingProjection::component("value"),
            None,
            Default::default(),
        );
        assert!(real_estimate_history_panel(AccumulatorState::Vector(vector.clone())).is_none());
        for _ in 0..16 {
            vector
                .ingest_vector(&[0.5], &Point::new(vec![], vec![], 1.0))
                .unwrap();
        }
        let panel = real_estimate_history_panel(AccumulatorState::Vector(vector))
            .expect("non-empty accumulator should produce history point");

        let PanelState::ScalarTimeseries { points, .. } = panel else {
            panic!("expected scalar timeseries");
        };
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].x, 16.0);
        assert_eq!(points[0].y, 0.5);
    }

    #[test]
    fn scalar_discrete_projection_contribution_bins_sum_to_integral() {
        let values = projected_values(DiscreteProjectionNormalization::Contribution);
        assert!((values[0] - 2.0).abs() < f64::EPSILON);
        assert!((values[1] + 1.0).abs() < f64::EPSILON);
        assert!((values.iter().sum::<f64>() - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn scalar_discrete_projection_conditional_mean_bins_use_bin_counts() {
        let values = projected_values(DiscreteProjectionNormalization::ConditionalMean);
        assert!((values[0] - 3.0).abs() < f64::EPSILON);
        assert!((values[1] + 3.0).abs() < f64::EPSILON);
        assert!((values.iter().sum::<f64>()).abs() < f64::EPSILON);
    }

    #[test]
    fn discrete_projection_skips_samples_outside_variable_depth_path() {
        let mut bins = BTreeMap::new();
        bins.insert("0".to_string(), discrete_bin(vec![0], 10, 10.0, 10.0));
        bins.insert("1/0".to_string(), discrete_bin(vec![1, 0], 10, 20.0, 40.0));
        bins.insert(
            "1/1/3".to_string(),
            discrete_bin(vec![1, 1, 3], 2, 6.0, 20.0),
        );
        let item = NamedDiscreteProjection {
            name: "leaf".to_string(),
            dims: vec![2],
            fixed_dims: BTreeMap::from([("0".to_string(), 1), ("1".to_string(), 1)]),
        };

        let projected = scalar_projected_bins(
            &bins,
            &item,
            &item.name,
            DiscreteProjectionNormalization::ConditionalMean,
            22,
            16,
            None,
        )
        .expect("project variable-depth bins");

        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0]["label"], "3");
        assert_eq!(projected[0]["value"], 3.0);
    }
}

#[cfg(test)]
mod stratification_panels {
    use super::*;
    use crate::core::{StratificationConfig, StratificationPlan};
    use crate::evaluation::accumulator::StratifiedAccumulatorState;
    #[test]
    fn hybrid_history_uses_conditional_errors_and_keeps_pooled_diagnostics() {
        let config = AccumulatorConfig::Gammaloop;
        let plan = StratificationPlan {
            proposal_id: "hybrid-history".into(),
            partition: StratificationConfig::Voronoi {
                domain: crate::Domain::strata(vec![2]),
                centers: vec![vec![-1., -2.], vec![1., 2.]]
                    .into_iter()
                    .enumerate()
                    .map(|(k, c)| (vec![k as i64], c))
                    .collect(),
                scales: None,
            },
            probabilities: Some(vec![0.25, 0.75]),
            components: vec!["real".into(), "imag".into()],
        };
        let mut state = StratifiedAccumulatorState::new(plan, config.clone()).unwrap();
        state.pooled.as_mut().unwrap().training_projection =
            crate::evaluation::evaluator::gammaloop::TrainingProjection::Imag;
        for _ in 0..64 {
            for (k, values, w, hit) in [(0, [0., 0.], 4., false), (1, [1., 2.], 4. / 3., true)] {
                state.push(k, &values, w, hit).unwrap();
                state
                    .pooled
                    .as_mut()
                    .unwrap()
                    .estimate
                    .ingest_vector(&values, &crate::Point::new(vec![], vec![], w))
                    .unwrap();
            }
        }
        let accumulator = AccumulatorState::Stratified(Box::new(state.clone()));
        assert_eq!(training_projection_label(&accumulator), "imag");
        let Some(PanelState::ScalarTimeseries { points, .. }) =
            real_estimate_history_panel(accumulator.clone())
        else {
            panic!("provisional history")
        };
        assert!(points[0].y_min.is_none() && points[0].y_max.is_none());
        assert_eq!(
            points[0].estimator,
            Some(crate::core::EstimateKind::Stratified)
        );
        assert!(imag_estimate_history_panel(accumulator.clone()).is_some());
        assert!(max_weight_summary_panel(accumulator.clone()).is_some());
        assert!(max_weight_points_panel(accumulator).is_some());
        for _ in 0..2 {
            state.push(0, &[-1., -2.], 4., true).unwrap();
            state
                .pooled
                .as_mut()
                .unwrap()
                .estimate
                .ingest_vector(&[-1., -2.], &crate::Point::new(vec![], vec![], 4.))
                .unwrap();
        }
        let expected = state.mean().unwrap();
        let accumulator = AccumulatorState::Stratified(Box::new(state));
        let restored = decode_aggregate_persisted_accumulator(
            &config,
            &accumulator.to_persistent_json().unwrap(),
        )
        .unwrap();
        assert!(accumulator_matches_requested_config(&restored, &config));
        for (index, panel) in [
            real_estimate_history_panel(restored.clone()),
            imag_estimate_history_panel(restored.clone()),
        ]
        .into_iter()
        .enumerate()
        {
            let PanelState::ScalarTimeseries { points, .. } = panel.unwrap() else {
                panic!()
            };
            assert_eq!(points[0].y, expected[index]);
            assert!(points[0].y_min.unwrap() < points[0].y);
        }
        let entries =
            serde_json::to_string(&base_estimate_summary_entries(&restored, None)).unwrap();
        assert!(entries.contains("stratified standard error"));
        assert!(!entries.contains("stratum_0_attempts"));
        #[cfg(feature = "symbolica")]
        assert!(gammaloop_histogram_bundle_panel(restored).is_some());
    }

    #[test]
    fn result_fields_match_and_rsd_uses_primary_stratified_uncertainty() {
        let config = AccumulatorConfig::scalar();
        let plan = StratificationPlan {
            proposal_id: "result".into(),
            partition: StratificationConfig::Voronoi {
                domain: crate::Domain::strata(vec![2]),
                centers: [(vec![0], vec![1.0]), (vec![1], vec![3.0])].into(),
                scales: None,
            },
            probabilities: Some(vec![0.5, 0.5]),
            components: vec!["value".into()],
        };
        let mut state = StratifiedAccumulatorState::new(plan, config.clone()).unwrap();
        let mut pooled = AccumulatorState::from_config(&config);
        for _ in 0..32 {
            for (k, value) in [1.0, 3.0].into_iter().enumerate() {
                state.push(k, &[value], 2.0, true).unwrap();
                let AccumulatorState::Vector(vector) = &mut pooled else {
                    unreachable!()
                };
                vector
                    .ingest_vector(&[value], &crate::Point::new(vec![], vec![], 2.0))
                    .unwrap();
            }
        }
        let stratified = AccumulatorState::Stratified(Box::new(state));
        let a = base_estimate_summary_entries(&stratified, None);
        let b = base_estimate_summary_entries(&pooled, None);
        assert_eq!(
            a.iter().map(|e| &e.key).collect::<Vec<_>>(),
            b.iter().map(|e| &e.key).collect::<Vec<_>>()
        );
        assert_eq!(component_rsd(&stratified, "value"), Some(0.0));
        assert!(component_rsd(&pooled, "value").unwrap() > 0.5);
        assert!((training_ess(&stratified).unwrap() - 1.0).abs() < 1e-12);
        assert!((training_ess(&pooled).unwrap() - 0.8).abs() < 1e-12);
        let PanelState::MultiTimeseries { series, .. } =
            rsd_history_panel(stratified.clone()).unwrap()
        else {
            panic!("RSD")
        };
        assert_eq!(series[0].points[0].y, 0.0);
        assert!(stratum_results_panel(stratified).is_some());
    }

    #[test]
    fn stratified_history_retains_estimator_identity_and_shows_zero_accounting() {
        let config = AccumulatorConfig::scalar();
        let plan = StratificationPlan {
            proposal_id: "history".into(),
            partition: StratificationConfig::Voronoi {
                domain: crate::Domain::strata(vec![2]),
                centers: vec![vec![-1.], vec![1.]]
                    .into_iter()
                    .enumerate()
                    .map(|(k, c)| (vec![k as i64], c))
                    .collect(),
                scales: None,
            },
            probabilities: Some(vec![0.5, 0.5]),
            components: vec!["value".into()],
        };
        let mut state = StratifiedAccumulatorState::new(plan, config.clone()).unwrap();
        for _ in 0..64 {
            state.push(0, &[0.], 2., false).unwrap();
            state.push(1, &[1.], 2., true).unwrap();
        }
        let state = AccumulatorState::Stratified(Box::new(state));
        let persisted = state.to_persistent_json().unwrap();
        let restored = decode_aggregate_persisted_accumulator(&config, &persisted).unwrap();
        assert_eq!(restored.kind_str(), "stratified");
        let entries = base_estimate_summary_entries(&restored, None);
        let value = |key: &str| &entries.iter().find(|entry| entry.key == key).unwrap().value;
        assert_eq!(value("component_value_mean")["value"], json!(1.0));
        assert!(value("component_value_mean")["error"].is_null());
        assert_eq!(value("component_value_mean")["pooled"]["mean"], json!(1.0));
        assert!(
            !entries
                .iter()
                .any(|entry| entry.key.starts_with("stratum_"))
        );
        let PanelState::Table { rows, .. } = stratum_results_panel(restored.clone()).unwrap()
        else {
            panic!("stratum table")
        };
        assert_eq!(rows[0][6]["value"], json!(0.0));
        assert!(rows[0][6]["error"].is_null());
        assert_eq!(rows[1][6]["error"], json!(0.0));
        assert!(
            rows[0]
                .last()
                .unwrap()
                .as_str()
                .unwrap()
                .contains("No matches")
        );
        assert!(
            value("uncertainty_status")
                .as_str()
                .unwrap()
                .contains("Unavailable")
        );
        assert!(real_estimate_history_panel(restored.clone()).is_some());
        assert!(rsd_history_panel(restored.clone()).is_none());
        let PanelState::ScalarTimeseries { points, .. } = ess_history_panel(restored).unwrap()
        else {
            panic!("ESS")
        };
        assert_eq!(points[0].y, 0.5);
    }
}
