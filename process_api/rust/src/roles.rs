//! The four worker roles. Implement one trait and pass the type to its runner.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    Batch, Domain, Error, EvaluationBatch, EvaluationRequest, EvaluatorDescriptor, Feedback, Result,
};

/// A process evaluator: one unweighted result per input sample.
pub trait Evaluator: Sized {
    /// Opt in to the `input_weights` capability when numerical evaluation
    /// depends on the weights, for example to choose a precision. Every
    /// request, including value-only and empty ones, then carries each
    /// sample's exact outer weight in `batch.weights()`, and requests without
    /// them are rejected. Values stay unweighted either way.
    const INPUT_WEIGHTS: bool = false;

    /// Construct from the run card's `args`. `domain` is the configured domain
    /// assertion; it is `None` during descriptor discovery.
    fn new(domain: Option<&Domain>, args: Value) -> Result<Self>;

    /// The domain, components and available result channels.
    fn descriptor(&self) -> EvaluatorDescriptor;

    /// Evaluate every row of `batch`, in order.
    ///
    /// Return values in `request.components` order, without sampling weights.
    /// `batch.weights()` holds the outer weights when sparse observables are
    /// requested, on every request with [`Evaluator::INPUT_WEIGHTS`], and is
    /// one otherwise; apply them exactly once, and only to sparse observable
    /// samples.
    fn evaluate(&mut self, batch: &Batch, request: &EvaluationRequest) -> Result<EvaluationBatch>;

    /// JSON metadata GammaBoard forwards to sampler initialization.
    fn metadata(&self) -> Value {
        json!({})
    }

    fn diagnostics(&mut self) -> Value {
        json!({})
    }
}

/// What a sampler is constructed from.
#[derive(Debug, Clone)]
pub struct SamplerInit {
    /// The domain to sample; includes stratum axes when stratified.
    pub domain: Domain,
    /// The run card's `args`.
    pub args: Value,
    /// The evaluator's metadata, `{}` when it provides none.
    pub evaluator_metadata: Value,
}

/// One sampler draw.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleBatch {
    /// `1..=max_samples` samples with positive, finite weights.
    pub batch: Batch,
    /// Samples left in the training window before this draw, at least the
    /// batch size. `None` is inference: no feedback is sent for this draw.
    pub training_remaining: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Generation {
    Batch(SampleBatch),
    /// Nothing to generate until pending feedback arrives.
    Waiting,
    /// The sampler has no further samples for this task.
    Finished,
}

/// One fixed discrete coordinate of a [`Subspace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct FixedDim {
    pub dim: usize,
    pub value: i64,
}

/// A discrete subspace: the listed dimensions are fixed, all others are
/// marginalized and continuous coordinates integrated.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Subspace {
    #[serde(default)]
    pub fixed_dims: Vec<FixedDim>,
}

/// A process sampler: generates weighted draws and adapts from feedback.
pub trait Sampler: Sized {
    /// Construct a fresh sampler.
    fn new(init: SamplerInit) -> Result<Self>;

    /// Restore exactly from [`Sampler::snapshot`] output, including RNG state,
    /// counters and whatever is needed to process pending feedback.
    fn from_snapshot(snapshot: Value, init: SamplerInit) -> Result<Self>;

    /// Transfer a trained proposal from an earlier stage into fresh counters.
    /// `source_args` belong to `source_state`; `init.args` are the destination's.
    fn from_stage(_source_state: Value, _source_args: Value, _init: SamplerInit) -> Result<Self> {
        Err(Error::msg("sampler does not support stage handoff"))
    }

    /// Return up to `max_samples` samples, or report waiting or finished.
    fn generate(&mut self, max_samples: usize) -> Result<Generation>;

    /// Consume the feedback of one complete draw, in generation order.
    fn feedback(&mut self, feedback: Feedback) -> Result<()>;

    /// Non-null JSON state; use `{}` when there is none.
    fn snapshot(&mut self) -> Result<Value>;

    /// Observe a successful database commit of this exact snapshot. Delivery
    /// can repeat or be missed, so this must be idempotent.
    fn checkpoint_committed(&mut self, _snapshot: &Value) -> Result<()> {
        Ok(())
    }

    /// One normalized joint density per row, or `None` where unavailable.
    fn pdf(&mut self, _points: &Batch) -> Result<Option<Vec<Option<f64>>>> {
        Ok(None)
    }

    /// One normalized probability mass per subspace, or `None` where unavailable.
    fn discrete_mass(&mut self, _subspaces: &[Subspace]) -> Result<Option<Vec<Option<f64>>>> {
        Ok(None)
    }

    fn diagnostics(&mut self) -> Value {
        json!({})
    }

    /// Optional JSON task output; separate from recovery state.
    fn persisted_output(&mut self) -> Value {
        Value::Null
    }
}

/// A process materializer: turns a latent batch into concrete samples.
pub trait Materializer: Sized {
    fn new(domain: &Domain, args: Value) -> Result<Self>;

    /// Return one sample per latent sample, in order, with positive weights.
    /// `latent_batch` is `{nr_samples, payload}`.
    fn materialize_batch(&mut self, latent_batch: &Value) -> Result<Batch>;
}

/// A process batch transform: replaces coordinates and total weights.
pub trait BatchTransform: Sized {
    fn new(domain: &Domain, args: Value) -> Result<Self>;

    /// Return one sample per input sample, in order. Output weights are the
    /// replacement total weights, including the input weight.
    fn transform_batch(&mut self, batch: &Batch) -> Result<Batch>;
}
