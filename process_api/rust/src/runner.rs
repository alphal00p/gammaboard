//! Request loops: framing, dispatch, array decoding and result validation.

use std::io::{self, BufRead, Write};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::batch::{json_batch, read_f64, read_u64, JsonBatch, Layout};
use crate::evaluation::{EvaluationEncoder, EVALUATION_PROTOCOL};
use crate::{
    ensure, wire, BatchCodec, BatchTransform, Domain, Error, EvaluationRequest, Evaluator,
    EvaluatorDescriptor, Feedback, Generation, Materializer, Result, Sampler, SamplerInit,
    StratumAssignments, Subspace, Weights,
};

type Reply = (Value, Vec<u8>);

trait Handler {
    fn handle(&mut self, method: &str, params: Value, binary: &[u8]) -> Result<Reply>;
}

fn serve(
    mut handler: impl Handler,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> io::Result<()> {
    while let Some(request) = wire::read_request(reader)? {
        match handler.handle(&request.method, request.params, &request.binary) {
            Ok((result, binary)) => wire::send_result(writer, &request.id, result, &binary)?,
            Err(error) => wire::send_error(writer, &request.id, &error.to_string())?,
        }
    }
    Ok(())
}

/// Serve on stdin/stdout until GammaBoard closes stdin.
fn run(handler: impl Handler) {
    if let Err(error) = serve(handler, &mut io::stdin().lock(), &mut io::stdout()) {
        eprintln!("gammaboard process worker stopped: {error}");
        std::process::exit(1);
    }
}

/// Report what a long-running callback is doing. It may be called from inside
/// any callback and does not complete the outstanding request.
pub fn progress(activity: &str) {
    let _ = wire::send_progress(&mut io::stdout().lock(), activity);
}

macro_rules! runners {
    ($($role:ident, $handler:ident, $run:ident, $serve:ident, $name:literal;)*) => {$(
        #[doc = concat!("Serve a process ", $name, " on stdin/stdout until stdin closes.")]
        pub fn $run<T: $role>() {
            run($handler::<T>::default())
        }

        #[doc = concat!("Serve a process ", $name, " on the given streams until end of input.")]
        pub fn $serve<T: $role>(
            reader: &mut impl BufRead,
            writer: &mut impl Write,
        ) -> io::Result<()> {
            serve($handler::<T>::default(), reader, writer)
        }
    )*};
}

runners! {
    Evaluator, EvaluatorHandler, run_evaluator, serve_evaluator, "evaluator";
    Sampler, SamplerHandler, run_sampler, serve_sampler, "sampler";
    Materializer, MaterializerHandler, run_materializer, serve_materializer, "materializer";
    BatchTransform, TransformHandler, run_batch_transform, serve_batch_transform, "batch transform";
}

#[derive(Deserialize)]
struct Initialize {
    protocol: String,
    role: String,
    #[serde(default)]
    domain: Option<Domain>,
    #[serde(default)]
    args: Value,
    #[serde(default)]
    evaluator_metadata: Value,
    #[serde(default)]
    initialization: Option<Initialization>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Initialization {
    Fresh {},
    Restore {
        state: Value,
    },
    FromStage {
        source_state: Value,
        source_args: Value,
    },
}

impl Initialize {
    /// Check the protocol and role, and normalize absent arguments to `{}`.
    fn parse(params: Value, role: &str) -> Result<Self> {
        let mut init = Self::deserialize(params)?;
        ensure!(
            init.protocol == wire::PROTOCOL,
            "unsupported protocol: {:?}",
            init.protocol
        );
        ensure!(
            init.role == role,
            "expected {role} role, got {:?}",
            init.role
        );
        for value in [&mut init.args, &mut init.evaluator_metadata] {
            if value.is_null() {
                *value = json!({});
            }
        }
        ensure!(init.args.is_object(), "args must be an object");
        Ok(init)
    }

    fn codec(&mut self) -> Result<BatchCodec> {
        BatchCodec::new(
            self.domain
                .take()
                .ok_or_else(|| Error::msg("initialize requires a domain"))?,
        )
    }
}

fn initialized<T>(state: &mut Option<T>) -> Result<&mut T> {
    state
        .as_mut()
        .ok_or_else(|| Error::msg("worker not initialized"))
}

fn unknown_method(method: &str) -> Error {
    Error::msg(format!("unknown method: {method}"))
}

fn plain(result: Value) -> Result<Reply> {
    Ok((result, Vec::new()))
}

/// Merge the offsets of a layout or JSON batch into a result object.
fn extend(result: &mut Value, fields: impl serde::Serialize) -> Result<()> {
    if let (Value::Object(result), Value::Object(fields)) = (result, serde_json::to_value(fields)?)
    {
        result.extend(fields);
    }
    Ok(())
}

struct EvaluatorHandler<E> {
    state: Option<(E, EvaluatorDescriptor, BatchCodec, EvaluationEncoder)>,
}

impl<E> Default for EvaluatorHandler<E> {
    fn default() -> Self {
        Self { state: None }
    }
}

#[derive(Deserialize)]
struct EvaluateParams {
    nr_samples: usize,
    outputs: EvaluationRequest,
    #[serde(default)]
    observable_weights: bool,
    #[serde(flatten)]
    layout: Layout,
}

impl<E: Evaluator> Handler for EvaluatorHandler<E> {
    fn handle(&mut self, method: &str, params: Value, binary: &[u8]) -> Result<Reply> {
        if method == "initialize" {
            let init = Initialize::parse(params, "evaluator")?;
            let evaluator = E::new(init.domain.as_ref(), init.args)?;
            let descriptor = evaluator.descriptor();
            descriptor.validate()?;
            ensure!(
                init.domain.is_none_or(|domain| domain == descriptor.domain),
                "configured domain does not match evaluator descriptor"
            );
            let result = json!({
                "ok": true,
                "metadata": evaluator.metadata(),
                "evaluation_protocol": EVALUATION_PROTOCOL,
                "descriptor": descriptor,
            });
            let codec = BatchCodec::new(descriptor.domain.clone())?;
            self.state = Some((evaluator, descriptor, codec, EvaluationEncoder::default()));
            return plain(result);
        }
        let (evaluator, descriptor, codec, encoder) = initialized(&mut self.state)?;
        match method {
            "diagnostics" => plain(json!({"diagnostics": evaluator.diagnostics()})),
            "evaluate" => {
                let params = EvaluateParams::deserialize(params)?;
                let request = params.outputs;
                request.validate(descriptor)?;
                ensure!(
                    request.observables || !params.observable_weights,
                    "unexpected observable weights"
                );
                let weights = if params.observable_weights {
                    Weights::Observable
                } else {
                    Weights::Unit
                };
                let batch =
                    codec.decode_binary(params.nr_samples, params.layout, binary, weights)?;
                let result = evaluator.evaluate(&batch, &request)?;
                encoder.encode(&result, &request, batch.len())
            }
            other => Err(unknown_method(other)),
        }
    }
}

struct SamplerHandler<S> {
    state: Option<(S, BatchCodec)>,
}

impl<S> Default for SamplerHandler<S> {
    fn default() -> Self {
        Self { state: None }
    }
}

#[derive(Deserialize)]
struct BatchParams {
    nr_samples: usize,
    #[serde(flatten)]
    batch: JsonBatch,
}

fn probabilities(values: Option<Vec<Option<f64>>>, size: usize, mass: bool) -> Result<Reply> {
    if let Some(values) = &values {
        ensure!(
            values.len() == size,
            "probability query response size mismatch"
        );
        ensure!(
            values
                .iter()
                .flatten()
                .all(|v| v.is_finite() && *v >= 0.0 && (!mass || *v <= 1.0)),
            "invalid normalized probability result"
        );
    }
    plain(json!({"values": values}))
}

fn feedback(params: &Value, binary: &[u8]) -> Result<Feedback> {
    #[derive(Deserialize)]
    struct Params {
        nr_values: usize,
        #[serde(default)]
        stratum_prefixes: Option<Vec<Vec<i64>>>,
    }
    let params = Params::deserialize(params)?;
    let words = if params.stratum_prefixes.is_some() {
        3
    } else {
        1
    };
    ensure!(
        params.nr_values.checked_mul(8 * words) == Some(binary.len()),
        "invalid feedback length"
    );
    let (values, labels) = binary.split_at(params.nr_values * 8);
    let strata = match params.stratum_prefixes {
        None => None,
        Some(prefixes) => {
            let labels = read_u64(labels)
                .into_iter()
                .map(usize::try_from)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let (requested, actual) = labels.split_at(params.nr_values);
            Some(StratumAssignments {
                prefixes,
                requested: requested.to_vec(),
                actual: actual.to_vec(),
            })
        }
    };
    Feedback::new(read_f64(values), strata)
}

impl<S: Sampler> Handler for SamplerHandler<S> {
    fn handle(&mut self, method: &str, params: Value, binary: &[u8]) -> Result<Reply> {
        if method == "initialize" {
            let mut init = Initialize::parse(params, "sampler")?;
            let codec = init.codec()?;
            let sampler_init = SamplerInit {
                domain: codec.domain().clone(),
                args: init.args,
                evaluator_metadata: init.evaluator_metadata,
            };
            let non_null = |value: Value, what: &str| {
                if value.is_null() {
                    Err(Error::msg(format!("{what} must not be null")))
                } else {
                    Ok(value)
                }
            };
            let sampler = match init.initialization.ok_or_else(|| {
                Error::msg("sampler initialization requires a tagged initialization object")
            })? {
                Initialization::Fresh {} => S::new(sampler_init)?,
                Initialization::Restore { state } => {
                    S::from_snapshot(non_null(state, "restore state")?, sampler_init)?
                }
                Initialization::FromStage {
                    source_state,
                    source_args,
                } => {
                    ensure!(
                        source_args.is_object(),
                        "from_stage source_args must be an object"
                    );
                    S::from_stage(
                        non_null(source_state, "from_stage source_state")?,
                        source_args,
                        sampler_init,
                    )?
                }
            };
            self.state = Some((sampler, codec));
            return plain(json!({"ok": true, "checkpoint_committed": true}));
        }
        let (sampler, codec) = initialized(&mut self.state)?;
        match method {
            "generate" => {
                let max_samples = params
                    .get("max_samples")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| Error::msg("max_samples must be a positive integer"))?;
                let draw = match sampler.generate(max_samples)? {
                    Generation::Waiting => return plain(json!({"kind": "waiting"})),
                    Generation::Finished => return plain(json!({"kind": "finished"})),
                    Generation::Batch(draw) => draw,
                };
                let nr_samples = draw.batch.len();
                ensure!(
                    (1..=max_samples).contains(&nr_samples),
                    "generated sample count is empty or exceeds max_samples"
                );
                ensure!(
                    draw.training_remaining.is_none_or(|n| n >= nr_samples),
                    "training_remaining must cover the generated samples"
                );
                let (layout, binary) = codec.encode_binary(&draw.batch)?;
                let mut result = json!({
                    "kind": "batch",
                    "nr_samples": nr_samples,
                    "training_remaining": draw.training_remaining,
                });
                extend(&mut result, layout)?;
                Ok((result, binary))
            }
            "feedback" => {
                sampler.feedback(feedback(&params, binary)?)?;
                plain(json!({"ok": true}))
            }
            "pdf" => {
                let BatchParams { nr_samples, batch } = BatchParams::deserialize(params)?;
                let points = codec.decode_json(nr_samples, batch, Weights::Unit)?;
                probabilities(sampler.pdf(&points)?, nr_samples, false)
            }
            "discrete_mass" => {
                let subspaces = match params.get("subspaces") {
                    None => Vec::new(),
                    Some(subspaces) => Vec::<Subspace>::deserialize(subspaces)?,
                };
                probabilities(sampler.discrete_mass(&subspaces)?, subspaces.len(), true)
            }
            "snapshot" => {
                let snapshot = sampler.snapshot()?;
                ensure!(
                    !snapshot.is_null(),
                    "sampler snapshot must not be null; use {{}} for empty state"
                );
                plain(json!({"snapshot": snapshot}))
            }
            "checkpoint_committed" => {
                let snapshot = params.get("snapshot").filter(|value| !value.is_null());
                sampler.checkpoint_committed(snapshot.ok_or_else(|| {
                    Error::msg("checkpoint_committed requires non-null snapshot")
                })?)?;
                plain(json!({"ok": true}))
            }
            "diagnostics" => plain(json!({"diagnostics": sampler.diagnostics()})),
            "persisted_output" => plain(json!({"output": sampler.persisted_output()})),
            other => Err(unknown_method(other)),
        }
    }
}

/// Encode a callback's batch, which must keep the request's sample count.
fn json_reply(codec: &BatchCodec, batch: &crate::Batch, nr_samples: usize) -> Result<Reply> {
    ensure!(batch.len() == nr_samples, "batch sample count mismatch");
    let mut result = Value::Object(Map::new());
    extend(&mut result, codec.encode_json(batch)?)?;
    plain(result)
}

fn nr_samples(params: &Value) -> Result<usize> {
    params
        .get("nr_samples")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| Error::msg("invalid sample count"))
}

struct MaterializerHandler<M> {
    state: Option<(M, BatchCodec)>,
}

impl<M> Default for MaterializerHandler<M> {
    fn default() -> Self {
        Self { state: None }
    }
}

impl<M: Materializer> Handler for MaterializerHandler<M> {
    fn handle(&mut self, method: &str, params: Value, _binary: &[u8]) -> Result<Reply> {
        if method == "initialize" {
            let mut init = Initialize::parse(params, "materializer")?;
            let codec = init.codec()?;
            self.state = Some((M::new(codec.domain(), init.args)?, codec));
            return plain(json!({"ok": true}));
        }
        let (materializer, codec) = initialized(&mut self.state)?;
        match method {
            "materialize_batch" => {
                let latent = params
                    .get("latent_batch")
                    .ok_or_else(|| Error::msg("missing latent_batch"))?;
                let batch = materializer.materialize_batch(latent)?;
                json_reply(codec, &batch, nr_samples(&params)?)
            }
            other => Err(unknown_method(other)),
        }
    }
}

struct TransformHandler<T> {
    state: Option<(T, BatchCodec)>,
}

impl<T> Default for TransformHandler<T> {
    fn default() -> Self {
        Self { state: None }
    }
}

impl<T: BatchTransform> Handler for TransformHandler<T> {
    fn handle(&mut self, method: &str, params: Value, _binary: &[u8]) -> Result<Reply> {
        if method == "initialize" {
            let mut init = Initialize::parse(params, "batch_transform")?;
            let codec = init.codec()?;
            self.state = Some((T::new(codec.domain(), init.args)?, codec));
            return plain(json!({"ok": true}));
        }
        let (transform, codec) = initialized(&mut self.state)?;
        match method {
            "transform_batch" => {
                let nr_samples = nr_samples(&params)?;
                let incoming =
                    codec.decode_json(nr_samples, json_batch(&params)?, Weights::Sampling)?;
                json_reply(codec, &transform.transform_batch(&incoming)?, nr_samples)
            }
            other => Err(unknown_method(other)),
        }
    }
}
