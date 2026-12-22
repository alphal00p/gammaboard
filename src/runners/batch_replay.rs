//! Offline replay of one stored batch through its task's evaluator.
//!
//! The batch input and the run and task configuration are read through a
//! read-only database session. The replay then repeats the evaluator worker's
//! claim path: build, materialize, stratify, transform, evaluate and validate.
//! Nothing is claimed, submitted or written. It reports the outcome together
//! with the floating-point environment of the threads involved, so a failure
//! that depends on FTZ/DAZ can be told apart from one that does not.
use crate::Domain;
use crate::core::{
    BatchTransformConfig, EngineError, EvaluationBatch, EvaluatorConfig, RunSpecStore, RunTaskStore,
};
use crate::evaluation::{Batch, BatchResult, EvalBatchOptions, Evaluator, EvaluatorBatch};
use crate::runners::stage_context::{SamplerInitialization, resolve_stage_context};
use crate::utils::float_env::{FpControl, FpControlChange};
use anyhow::{Context, bail};
use serde::Serialize;
use sqlx::postgres::PgPoolOptions;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Native evaluators (GammaLoop map compilation) need a large stack.
const STACK_SIZE: usize = 64 * 1024 * 1024;

/// Where the batch is evaluated relative to the evaluator build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayThread {
    /// On the thread that built the evaluator, as an evaluator worker does.
    #[default]
    Build,
    /// On a new thread that has never loaded the evaluator's libraries.
    Fresh,
}

impl std::str::FromStr for ReplayThread {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "build" => Ok(Self::Build),
            "fresh" => Ok(Self::Fresh),
            other => Err(format!(
                "unknown replay thread {other:?}; use build or fresh"
            )),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ReplayOptions {
    pub batch_id: i64,
    /// Replace the GammaLoop state folder of the task's evaluator.
    pub state_folder: Option<PathBuf>,
    pub thread: ReplayThread,
    /// Load this MXCSR control state on the evaluation thread before evaluating,
    /// e.g. `0x9fc0` to evaluate under FTZ/DAZ like a pre-guard worker.
    pub float_environment: Option<FpControl>,
}

/// The stored batch row, as it was before the replay.
#[derive(Debug, Clone, Serialize)]
pub struct StoredBatch {
    pub id: i64,
    pub run_id: i32,
    pub task_id: i64,
    pub status: String,
    pub retry_count: i32,
    pub reclaim_count: i32,
    pub last_error: Option<String>,
    pub samples: usize,
    pub requires_training_values: bool,
    pub stratified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayOutcome {
    /// Evaluated, and both validations accepted the result.
    Valid,
    /// Evaluated, but a validation rejected the result.
    Invalid,
    /// Building, materializing or evaluating failed.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayStage {
    Build,
    Materialize,
    Evaluate,
    Validate,
}

/// MXCSR control states during the replay. `None` on architectures without MXCSR.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FpControlTrace {
    /// The build thread before building.
    pub before_build: Option<FpControl>,
    /// What native code changed while building; it has been restored.
    pub build_change: Option<FpControlChange>,
    /// The build thread after building: what a worker evaluates with.
    pub after_build: Option<FpControl>,
    /// The state requested with `--mxcsr`.
    pub forced: Option<FpControl>,
    /// The evaluation thread immediately before evaluating.
    pub evaluation: Option<FpControl>,
    /// The evaluation thread after evaluating and validating.
    pub after_evaluation: Option<FpControl>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationOutcome {
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<Result<(), EngineError>> for ValidationOutcome {
    fn from(result: Result<(), EngineError>) -> Self {
        Self {
            valid: result.is_ok(),
            error: result.err().map(|err| err.to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplayReport {
    pub batch: StoredBatch,
    pub evaluator: &'static str,
    /// The GammaLoop state folder used, after resource-root resolution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_folder: Option<PathBuf>,
    pub thread: ReplayThread,
    pub outcome: ReplayOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<ReplayStage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub float_environment: FpControlTrace,
    /// The worker's validation of the result, on the evaluation thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluation_validation: Option<ValidationOutcome>,
    /// The same validation with the IEEE default environment, as at submission.
    /// The outcome is `invalid` if either rejects the result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_environment_validation: Option<ValidationOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eval_time_ms: Option<f64>,
}

/// Everything the replay needs, loaded before any native code runs.
struct ReplayInputs {
    stored: StoredBatch,
    batch: EvaluationBatch,
    domain: Domain,
    evaluator_config: EvaluatorConfig,
    sampler: SamplerInitialization,
    batch_transforms: Vec<BatchTransformConfig>,
    state_folder: Option<PathBuf>,
}

/// Replay `options.batch_id` against the database at `database_url`.
///
/// Every session is read-only (`default_transaction_read_only`). An `Err`
/// means the replay could not start, for example because the batch or its
/// input no longer exists; evaluation failures are part of the report.
pub async fn replay_batch(
    database_url: &str,
    options: ReplayOptions,
) -> anyhow::Result<ReplayReport> {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(30))
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query(
                    "SELECT set_config('default_transaction_read_only','on',false), \
                     set_config('statement_timeout','30s',false), \
                     set_config('lock_timeout','5s',false)",
                )
                .execute(connection)
                .await?;
                Ok(())
            })
        })
        .connect(database_url)
        .await
        .context("cannot connect to the database")?;
    let loaded = load(&pool, &options).await;
    pool.close().await;
    let inputs = loaded?;
    tokio::task::spawn_blocking(move || execute(inputs, &options))
        .await
        .context("replay thread failed")
}

async fn load(pool: &sqlx::PgPool, options: &ReplayOptions) -> anyhow::Result<ReplayInputs> {
    crate::stores::bootstrap::check_database_compatibility(pool).await?;
    let batch_id = options.batch_id;
    type Row = (
        i32,
        i64,
        bool,
        String,
        Option<i32>,
        i32,
        Option<String>,
        Option<Vec<u8>>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT b.run_id, b.task_id, b.requires_training_values, b.status, b.retry_count, \
         b.reclaim_count, b.last_error, i.latent_batch \
         FROM batches b LEFT JOIN batch_inputs i ON i.batch_id = b.id WHERE b.id = $1",
    )
    .bind(batch_id)
    .fetch_optional(pool)
    .await?;
    let Some((run_id, task_id, requires_training_values, status, retry, reclaim, error, input)) =
        row
    else {
        bail!("batch {batch_id} does not exist");
    };
    let input = input.with_context(|| format!("batch {batch_id} has no stored input any more"))?;
    let batch = EvaluationBatch::from_bytes(&input)
        .with_context(|| format!("cannot decode the input of batch {batch_id}"))?;
    let stored = StoredBatch {
        id: batch_id,
        run_id,
        task_id,
        status,
        retry_count: retry.unwrap_or(0),
        reclaim_count: reclaim,
        last_error: error,
        samples: batch.samples.nr_samples,
        requires_training_values,
        stratified: batch.stratification.is_some(),
    };

    let store = crate::stores::PgStore::new(pool.clone());
    let run = store
        .load_run_spec(run_id)
        .await?
        .with_context(|| format!("run {run_id} of batch {batch_id} no longer exists"))?;
    let task = store
        .load_run_task(task_id)
        .await?
        .with_context(|| format!("task {task_id} of batch {batch_id} no longer exists"))?;
    // The same resolution as an evaluator worker starting this task.
    let resolved = resolve_stage_context(&store, run_id, &task, task.sequence_nr, None).await?;
    let mut evaluator_config = resolved.evaluator_config;
    let state_folder = override_state_folder(
        &mut evaluator_config,
        options.state_folder.as_ref(),
        task_id,
    )?;
    let evaluator_domain = evaluator_config
        .resolve_domain()
        .context("cannot resolve the evaluator domain")?;
    if evaluator_domain != run.domain {
        bail!(
            "task {task_id} evaluator domain {evaluator_domain:?} does not match run domain {:?}",
            run.domain
        );
    }
    Ok(ReplayInputs {
        stored,
        batch,
        domain: run.domain,
        evaluator_config,
        sampler: resolved.sampler,
        batch_transforms: resolved.batch_transforms,
        state_folder,
    })
}

/// Applies `--state-folder` to the native GammaLoop configuration, also a
/// group's child, and returns the resolved state folder to report.
fn override_state_folder(
    evaluator_config: &mut EvaluatorConfig,
    folder: Option<&PathBuf>,
    task_id: i64,
) -> anyhow::Result<Option<PathBuf>> {
    if let Some(folder) = folder
        && !evaluator_config.set_gammaloop_state_folder(folder.clone())
    {
        bail!(
            "--state-folder applies to GammaLoop evaluators; task {task_id} uses a {} evaluator",
            evaluator_config.kind_str()
        );
    }
    evaluator_config
        .gammaloop_params()
        .map(|params| {
            crate::resources::resolve_resource_path(&params.state_folder)
                .map_err(|err| anyhow::anyhow!("{err}"))
        })
        .transpose()
}

/// What happened on the evaluation thread.
#[derive(Default)]
struct Evaluation {
    evaluation: Option<FpControl>,
    after_evaluation: Option<FpControl>,
    failure: Option<(ReplayStage, String)>,
    result: Option<(BatchResult, usize)>,
    validation: Option<Result<(), EngineError>>,
    eval_time_ms: Option<f64>,
}

enum Built {
    Evaluated(Box<Evaluation>),
    Ready(Box<dyn Evaluator>),
    Failed(String),
}

fn execute(inputs: ReplayInputs, options: &ReplayOptions) -> ReplayReport {
    let mut report = ReplayReport {
        batch: inputs.stored.clone(),
        evaluator: inputs.evaluator_config.kind_str(),
        state_folder: inputs.state_folder.clone(),
        thread: options.thread,
        outcome: ReplayOutcome::Failed,
        stage: None,
        error: None,
        float_environment: FpControlTrace {
            forced: options.float_environment,
            ..Default::default()
        },
        evaluation_validation: None,
        default_environment_validation: None,
        warnings: Vec::new(),
        eval_time_ms: None,
    };
    let inputs = &inputs;
    let forced = options.float_environment;
    let thread = options.thread;
    let built = on_thread("replay-build", || {
        let before = FpControl::current();
        let (evaluator, build) = inputs.evaluator_config.build_with_report();
        let after = FpControl::current();
        let built = match evaluator {
            Err(err) => Built::Failed(err.to_string()),
            Ok(mut evaluator) if thread == ReplayThread::Build => {
                Built::Evaluated(Box::new(evaluate(evaluator.as_mut(), inputs, forced)))
            }
            Ok(evaluator) => Built::Ready(evaluator),
        };
        (before, build, after, built)
    });
    let (before, build, after, built) = match built {
        Ok(built) => built,
        Err(err) => {
            report.stage = Some(ReplayStage::Build);
            report.error = Some(err);
            return report;
        }
    };
    report.float_environment.before_build = before;
    report.float_environment.build_change = build.float_environment_change;
    report.float_environment.after_build = after;
    report.warnings = build.warnings;
    let evaluation = match built {
        Built::Failed(err) => {
            report.stage = Some(ReplayStage::Build);
            report.error = Some(err);
            return report;
        }
        Built::Evaluated(evaluation) => *evaluation,
        Built::Ready(mut evaluator) => {
            match on_thread("replay-evaluate", move || {
                evaluate(evaluator.as_mut(), inputs, forced)
            }) {
                Ok(evaluation) => evaluation,
                Err(err) => Evaluation {
                    failure: Some((ReplayStage::Evaluate, err)),
                    ..Default::default()
                },
            }
        }
    };
    report.float_environment.evaluation = evaluation.evaluation;
    report.float_environment.after_evaluation = evaluation.after_evaluation;
    report.eval_time_ms = evaluation.eval_time_ms;
    if forced.is_none()
        && let Some(environment) = evaluation.evaluation
        && environment != FpControl::IEEE_DEFAULT
    {
        report.warnings.push(format!(
            "the evaluation thread ran with {environment}, not the IEEE default"
        ));
    }
    if let Some((stage, err)) = evaluation.failure {
        report.stage = Some(stage);
        report.error = Some(err);
        return report;
    }
    let Some((result, samples)) = evaluation.result else {
        return report;
    };
    report.evaluation_validation = evaluation.validation.map(ValidationOutcome::from);
    // Validation reads subnormal values, which DAZ treats as zero. Repeat it as
    // submission does, with the IEEE default environment.
    let requires_training_values = inputs.stored.requires_training_values;
    let checked = on_thread("replay-validate", || {
        let _ = FpControl::IEEE_DEFAULT.apply();
        ValidationOutcome::from(result.validate_for_batch(samples, requires_training_values))
    });
    match checked {
        Ok(validation) => report.default_environment_validation = Some(validation),
        Err(err) => report.warnings.push(err),
    }
    let thread = report.evaluation_validation.clone();
    let default = report.default_environment_validation.clone();
    let rejected = thread.iter().chain(&default).find(|check| !check.valid);
    report.outcome = if rejected.is_some() {
        ReplayOutcome::Invalid
    } else {
        ReplayOutcome::Valid
    };
    report.error = rejected.and_then(|check| check.error.clone());
    report.stage = rejected.map(|_| ReplayStage::Validate);
    match (
        thread.map(|check| check.valid),
        default.map(|check| check.valid),
    ) {
        (Some(true), Some(false)) => report.warnings.push(
            "the evaluation thread accepted the result but the IEEE default environment \
             rejects it: a worker evaluating like this submits a result that submission \
             validation rejects"
                .into(),
        ),
        (Some(false), Some(true)) => report.warnings.push(
            "only the evaluation thread's floating-point environment rejects the result; \
             it is valid with the IEEE default environment"
                .into(),
        ),
        _ => {}
    }
    report
}

fn evaluate(
    evaluator: &mut dyn Evaluator,
    inputs: &ReplayInputs,
    forced: Option<FpControl>,
) -> Evaluation {
    let mut evaluation = Evaluation::default();
    if let Some(environment) = forced
        && let Err(err) = environment.apply()
    {
        evaluation.failure = Some((ReplayStage::Evaluate, err));
        return evaluation;
    }
    evaluation.evaluation = FpControl::current();
    let materialized = guarded(|| materialize(inputs));
    let (batch, labels) = match materialized {
        Ok(materialized) => materialized,
        Err(err) => {
            evaluation.failure = Some((ReplayStage::Materialize, err));
            evaluation.after_evaluation = FpControl::current();
            return evaluation;
        }
    };
    let started = Instant::now();
    let result = guarded(|| {
        evaluator.eval_batch(
            &batch,
            &inputs.batch.accumulator,
            EvalBatchOptions {
                require_training_values: inputs.stored.requires_training_values,
                stratification: inputs.batch.stratification.as_ref().zip(labels.as_deref()),
            },
        )
    });
    evaluation.eval_time_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
    match result {
        Ok(result) => {
            evaluation.validation = Some(
                result.validate_for_batch(batch.len(), inputs.stored.requires_training_values),
            );
            evaluation.result = Some((result, batch.len()));
        }
        Err(err) => evaluation.failure = Some((ReplayStage::Evaluate, err)),
    }
    evaluation.after_evaluation = FpControl::current();
    evaluation
}

/// The worker's materialization: sampler materializer, stratification,
/// batch transforms and domain validation.
fn materialize(inputs: &ReplayInputs) -> Result<(Batch, Option<Vec<usize>>), EngineError> {
    let domain = &inputs.domain;
    let mut materializer = inputs.sampler.build_materializer(domain)?;
    materializer.validate_domain(&inputs.sampler.config().sampling_domain(domain)?)?;
    let mut batch = materializer.materialize_batch(&inputs.batch.samples)?;
    let labels = match &inputs.batch.stratification {
        Some(plan) => {
            let (physical, strata) =
                crate::evaluation::stratification::integrand_batch(batch, plan)?;
            batch = physical;
            Some(strata)
        }
        None => None,
    };
    for config in &inputs.batch_transforms {
        batch = config.build(domain)?.apply(batch)?;
    }
    if batch.len() != inputs.batch.samples.nr_samples {
        return Err(EngineError::eval(
            "materializers and transforms must preserve sample count",
        ));
    }
    batch.validate_domain(domain).map_err(|err| {
        EngineError::engine(format!(
            "materialized batch does not match run domain: {err}"
        ))
    })?;
    Ok((batch, labels))
}

fn guarded<T>(action: impl FnOnce() -> Result<T, EngineError>) -> Result<T, String> {
    match std::panic::catch_unwind(AssertUnwindSafe(action)) {
        Ok(result) => result.map_err(|err| err.to_string()),
        Err(payload) => Err(format!("panicked: {}", panic_message(payload.as_ref()))),
    }
}

/// Run `action` on a new named thread and wait for it.
fn on_thread<T: Send>(name: &str, action: impl FnOnce() -> T + Send) -> Result<T, String> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name(name.into())
            .stack_size(STACK_SIZE)
            .spawn_scoped(scope, action)
            .map_err(|err| format!("cannot start the {name} thread: {err}"))?
            .join()
            .map_err(|payload| {
                format!(
                    "the {name} thread panicked: {}",
                    panic_message(payload.as_ref())
                )
            })
    })
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(card: &str) -> EvaluatorConfig {
        toml::from_str(card).unwrap()
    }

    #[test]
    fn state_folder_overrides_reach_a_groups_native_gammaloop_child() {
        let gammaloop = "kind = 'gammaloop'\nstate_folder = '/states/recorded'";
        let group = "kind = 'group_mean'\nviews = 2\n\
                     child = { kind = 'gammaloop', state_folder = '/states/recorded' }";
        let replacement = PathBuf::from("/states/replacement");
        for card in [gammaloop, group] {
            let mut evaluator = config(card);
            assert_eq!(
                override_state_folder(&mut evaluator, None, 1).unwrap(),
                Some(PathBuf::from("/states/recorded")),
                "{card}"
            );
            assert_eq!(evaluator, config(card));
            assert_eq!(
                override_state_folder(&mut evaluator, Some(&replacement), 1).unwrap(),
                Some(replacement.clone()),
                "{card}"
            );
            let params = evaluator.gammaloop_params().unwrap();
            assert_eq!(params.state_folder, replacement);
            // Only the folder changes.
            let mut expected = config(card);
            expected.set_gammaloop_state_folder(replacement.clone());
            assert_eq!(evaluator, expected);
            assert_eq!(evaluator.kind_str(), config(card).kind_str());
        }

        for card in [
            "kind = 'unit'\ncontinuous_dims = 1",
            "kind = 'group_mean'\nviews = 2\nchild = { kind = 'unit', continuous_dims = 1 }",
        ] {
            let mut evaluator = config(card);
            assert_eq!(
                override_state_folder(&mut evaluator, None, 3).unwrap(),
                None
            );
            let error = override_state_folder(&mut evaluator, Some(&replacement), 3)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("task 3 uses a {} evaluator", evaluator.kind_str())),
                "{error}"
            );
            assert_eq!(evaluator, config(card));
        }
    }
}
